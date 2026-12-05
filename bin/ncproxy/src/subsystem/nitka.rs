use std::{
  collections::BTreeMap,
  fs::{self, File, OpenOptions},
  io,
  os::unix::{
    fs::{FileTypeExt, OpenOptionsExt, PermissionsExt},
    net::{UnixListener, UnixStream},
  },
  path::Path,
  time::Duration,
};

use nanocl_error::{
  http::HttpResult,
  http_client::HttpClientError,
  io::{IoError, IoResult},
};
use nanocld_client::{
  ConnectOpts, NanocldClient,
  stubs::{
    generic::{GenericClause, GenericFilter},
    resource_kind::{ResourceKindPartial, ResourceKindSpec},
  },
};
use ntex::{http::StatusCode, web};
use serde_json::Value;

use crate::{
  cli::Cli,
  models::nitka_rule::HttpCargoRule,
  utils::{nitka_api, nitka_rule},
};

const KIND: &str = "ncproxy.io/http-cargo";
const VERSION: &str = "v0.1";
const POLL_INTERVAL: Duration = Duration::from_secs(3);

async fn apply(
  payload: web::types::Json<Value>,
) -> HttpResult<web::HttpResponse> {
  // The callback precedes the database commit. Validate the declaration here
  // and let the reconciler see it only once nanocld has committed it.
  nitka_rule::parse(&payload)?;
  Ok(web::HttpResponse::Ok().json(&payload.into_inner()))
}

async fn remove() -> web::HttpResponse {
  // Idempotent admission, including rollback callbacks for an absent rule.
  web::HttpResponse::Ok().build()
}

fn bind_callback(path: &Path) -> io::Result<(UnixListener, File)> {
  let mut lock_path = path.as_os_str().to_owned();
  lock_path.push(".lock");
  let lock = OpenOptions::new()
    .read(true)
    .write(true)
    .create(true)
    .truncate(false)
    .mode(0o600)
    .custom_flags(libc::O_NOFOLLOW)
    .open(lock_path)?;
  lock.try_lock().map_err(io::Error::from)?;

  // ntex's bind helper would unlink an existing socket even if it is live.
  match fs::symlink_metadata(path) {
    Ok(metadata) if metadata.file_type().is_socket() => {
      match UnixStream::connect(path) {
        Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => {
          fs::remove_file(path)?;
        }
        _ => return Err(io::Error::from(io::ErrorKind::AddrInUse)),
      }
    }
    Ok(_) => return Err(io::Error::from(io::ErrorKind::AddrInUse)),
    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
    Err(err) => return Err(err),
  }
  let listener = UnixListener::bind(path)?;
  fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
  Ok((listener, lock))
}

async fn register(client: &NanocldClient, url: &str) -> IoResult<()> {
  match client.inspect_resource_kind_version(KIND, VERSION).await {
    Ok(existing) if existing.data.url.as_deref() == Some(url) => Ok(()),
    Ok(_) => Err(IoError::invalid_input(
      KIND,
      "the registered callback URL differs from this controller's socket",
    )),
    Err(HttpClientError::HttpError(err))
      if err.status == StatusCode::NOT_FOUND =>
    {
      client
        .create_resource_kind(&ResourceKindPartial {
          name: KIND.to_owned(),
          version: VERSION.to_owned(),
          metadata: None,
          data: ResourceKindSpec {
            schema: None,
            url: Some(url.to_owned()),
          },
        })
        .await?;
      Ok(())
    }
    Err(err) => Err(err.into()),
  }
}

async fn read_rules(
  client: &NanocldClient,
) -> IoResult<BTreeMap<String, HttpCargoRule>> {
  // Read declarations in one daemon query. A capped result cannot be assumed
  // complete and must never be published as a snapshot.
  const LIMIT: usize = 257;
  let filter = GenericFilter::new()
    .limit(LIMIT)
    .r#where("kind", GenericClause::Eq(KIND.to_owned()));
  let resources = client.list_resource(Some(&filter)).await?;
  if resources.len() >= LIMIT {
    return Err(IoError::other(
      KIND,
      "too many rules for one Nitka revision",
    ));
  }
  resources
    .into_iter()
    .map(|resource| {
      let spec = resource.spec;
      if spec.version != VERSION {
        return Err(IoError::invalid_data(
          KIND,
          "unsupported HTTP Cargo rule version",
        ));
      }
      Ok((spec.resource_key, nitka_rule::parse(&spec.data)?))
    })
    .collect()
}

async fn reconcile(
  client: &NanocldClient,
  callback_url: &str,
  socket: &Path,
) -> IoResult<(i64, usize)> {
  register(client, callback_url).await?;
  let rules = read_rules(client).await?;
  let desired = nitka_rule::compile(&rules, client).await?;
  let revision = nitka_api::converge(socket, &desired).await?;
  Ok((revision, rules.len()))
}

pub(crate) async fn run(cli: &Cli, socket: &Path) -> io::Result<()> {
  let callback = cli
    .callback_socket
    .as_deref()
    .unwrap_or(Path::new("/run/nanocl/nitka-proxy.sock"));
  let daemon = cli
    .nanocl_socket
    .as_deref()
    .unwrap_or(Path::new("/run/nanocl/nanocl.sock"));
  if !callback.is_absolute() || !daemon.is_absolute() || !socket.is_absolute() {
    return Err(io::Error::new(
      io::ErrorKind::InvalidInput,
      "Nitka, callback and NanoCL sockets require absolute paths",
    ));
  }
  let callback_url = format!("unix://{}", callback.display());
  let client = NanocldClient::connect_to(&ConnectOpts {
    url: format!("unix://{}", daemon.display()),
    ..Default::default()
  })
  .map_err(IoError::into_inner)?;
  let (listener, _callback_lock) = bind_callback(callback)?;
  let server = web::server(async |_| {
    web::App::new()
      .service(
        web::resource("/health").route(web::get().to(crate::services::health)),
      )
      .service(
        web::resource(format!("/{VERSION}/rules/{{name}}"))
          .route(web::put().to(apply))
          .route(web::delete().to(remove)),
      )
  })
  .workers(1)
  .listen_uds(listener, ntex::SharedCfg::default())?
  .run();

  let socket = socket.to_owned();
  let task = ntex::rt::spawn(async move {
    let mut last_settled = None;
    loop {
      match reconcile(&client, &callback_url, &socket).await {
        Ok((revision, count)) => {
          if last_settled != Some(revision) {
            log::info!(
              "Nitka active revision {revision} settled ({count} HTTP Cargo rules)"
            );
          }
          last_settled = Some(revision);
        }
        Err(err) => {
          log::warn!("Nitka reconciliation pending: {err}");
          last_settled = None;
        }
      }
      ntex::time::sleep(POLL_INTERVAL).await;
    }
  });
  let result = server.await;
  task.cancel();
  result
}
