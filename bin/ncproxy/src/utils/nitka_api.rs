use std::{
  collections::BTreeSet,
  io::{self, ErrorKind},
  path::Path,
  time::Duration,
};

use nanocl_error::io::{IoError, IoResult};
use ntex::{
  client::{Client, ClientConfig, ClientResponse},
  http::StatusCode,
};
use serde::{Serialize, de::DeserializeOwned};

use crate::models::nitka_api::{
  ApplyAdmission, ApplyList, ApplyReply, ApplyState, Batch, BatchOperation,
  ErrorReply, NITKA_COMMIT, NitkaResource, Owner, Reply, ResourceKey,
  ResourceList, RevisionReply, RevisionRequest, Status, is_ncproxy_name,
};

const API_VERSION: u32 = 1;
const MAX_BATCH_OPERATIONS: usize = 256;
const MAX_RESOURCES: usize = 4_096;
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
const CONVERGENCE_TIMEOUT: Duration = Duration::from_secs(12);
const POLL_INTERVAL: Duration = Duration::from_millis(150);

/// Publish one complete NanoCL graph and confirm its exact active revision.
pub(crate) async fn converge(
  socket: &Path,
  desired: &[NitkaResource],
) -> IoResult<i64> {
  // The host string is only an HTTP authority. This connector dials Unix sockets.
  let socket = socket.to_owned();
  let client = Client::builder()
    .connector(async move |cfg: &ntex::SharedCfg, _| {
      Ok(
        ntex::rt::unix_connect(&socket, cfg.clone())
          .await
          .map_err(ntex::connect::ConnectError::from)?,
      )
    })
    .build(
      ntex::SharedCfg::new("nitka-control")
        .add(ClientConfig::new().set_response_payload_limit(MAX_BODY_BYTES)),
    );

  tokio::time::timeout(CONVERGENCE_TIMEOUT, async {
    loop {
      match converge_once(&client, desired).await {
        // Every retry starts with fresh Nitka state. This is safe even if a
        // timed-out mutation is still completing, because the batch has CAS.
        Err(err) if err.inner.kind() == ErrorKind::WouldBlock => {
          log::debug!("Retrying Nitka convergence: {err}");
          tokio::time::sleep(POLL_INTERVAL).await;
        }
        result => return result,
      }
    }
  })
  .await
  .map_err(|_| {
    let path = "/v1/status";
    IoError::with_context(
      format!("Nitka {path}"),
      io::Error::new(
        ErrorKind::TimedOut,
        "active settlement was not confirmed",
      ),
    )
  })?
}

async fn converge_once(
  client: &Client,
  desired: &[NitkaResource],
) -> IoResult<i64> {
  let before = read_status(client).await?;
  let inventory: ResourceList = get(client, "/v1/resources").await?;
  if inventory.desired_revision != before.desired_revision {
    return Err(retry("desired revision changed during discovery"));
  }
  let batch = plan_batch(&inventory, desired)?;
  let revision = if batch.operations.is_empty() {
    inventory.desired_revision
  } else {
    let committed: RevisionReply =
      post(client, "/v1/resources/batch", &batch, StatusCode::OK).await?;
    committed.desired_revision
  };

  let status = read_status(client).await?;
  check_revision(&status, &before.store_instance_id, revision)?;
  if !status.is_settled(revision) {
    settle(client, &status, revision).await?;
  }
  Ok(revision)
}

fn plan_batch<'a>(
  inventory: &'a ResourceList,
  desired: &'a [NitkaResource],
) -> IoResult<Batch<'a>> {
  if !(0..=MAX_RESOURCES).contains(&inventory.resources.len())
    || inventory.desired_revision < 0
  {
    return Err(invalid_reply("/v1/resources"));
  }

  let mut desired_keys = BTreeSet::new();
  let mut operations = Vec::new();
  for resource in desired {
    if !is_ncproxy_name(&resource.name)
      || !desired_keys.insert((resource.kind.as_str(), resource.name.as_str()))
    {
      return Err(IoError::invalid_input(
        "Nitka managed resource",
        "duplicate or unreserved resource identity",
      ));
    }
    // Nitka canonicalizes specs and recognizes no-op upserts. Submit full
    // specs so an out-of-band edit or a removed policy is overwritten.
    operations.push(BatchOperation::Upsert { resource });
  }
  for resource in &inventory.resources {
    if resource.is_managed()
      && !desired_keys
        .contains(&(resource.kind.as_str(), resource.name.as_str()))
    {
      operations.push(BatchOperation::Delete {
        key: ResourceKey {
          kind: &resource.kind,
          name: &resource.name,
        },
      });
    }
  }
  if operations.len() > MAX_BATCH_OPERATIONS {
    return Err(IoError::invalid_input(
      "Nitka desired revision",
      "complete publication exceeds the 256-operation batch limit",
    ));
  }
  Ok(Batch {
    api_version: API_VERSION,
    expected_desired_revision: inventory.desired_revision,
    owner: Owner::WRITER,
    operations,
  })
}

async fn read_status(client: &Client) -> IoResult<Status> {
  let status: Status = get(client, "/v1/status").await?;
  if status.build.source_commit.as_deref() != Some(NITKA_COMMIT)
    || status.build.source_dirty != Some(false)
  {
    return Err(IoError::invalid_data(
      "Nitka build identity".to_owned(),
      format!("expected a clean build of {NITKA_COMMIT}"),
    ));
  }
  if !status.is_running() {
    return Err(retry("control service or coordinator is not running"));
  }
  Ok(status)
}

fn check_revision(status: &Status, store: &str, revision: i64) -> IoResult<()> {
  if status.store_instance_id != store || status.desired_revision != revision {
    return Err(retry(
      "desired revision or store changed during convergence",
    ));
  }
  Ok(())
}

async fn settle(
  client: &Client,
  status: &Status,
  revision: i64,
) -> IoResult<()> {
  // A previous admission may have succeeded despite a lost HTTP response.
  let pending = if status.in_flight_apply_id.is_some()
    || status.reconcile_queue_depth.is_some_and(|depth| depth > 0)
  {
    let history: ApplyList = get(client, "/v1/applies").await?;
    history.applies.into_iter().find(|apply| {
      apply.desired_revision == revision && apply.state.is_pending()
    })
  } else {
    None
  };
  let id = match pending {
    Some(apply) => apply.apply_id,
    None => {
      let request = RevisionRequest {
        api_version: API_VERSION,
        desired_revision: revision,
      };
      let admission: ApplyAdmission =
        post(client, "/v1/reconcile", &request, StatusCode::ACCEPTED).await?;
      if admission.desired_revision != revision {
        return Err(invalid_reply("/v1/reconcile"));
      }
      admission.apply_id
    }
  };
  let path = apply_path(&id).ok_or_else(|| invalid_reply("/v1/reconcile"))?;
  loop {
    let reply: ApplyReply = get(client, &path).await?;
    let apply = reply.apply;
    if apply.apply_id != id || apply.desired_revision != revision {
      return Err(invalid_reply(&path));
    }
    match apply.state {
      state if state.is_pending() => tokio::time::sleep(POLL_INTERVAL).await,
      ApplyState::Activated | ApplyState::Refreshed | ApplyState::Unchanged => {
        let active = read_status(client).await?;
        check_revision(&active, &status.store_instance_id, revision)?;
        return if active.is_settled(revision) {
          Ok(())
        } else {
          Err(retry("active revision does not match the settled apply"))
        };
      }
      ApplyState::Superseded => return Err(retry("apply was superseded")),
      _ => {
        let category = apply.reason.map_or_else(
          || "no reason supplied".to_owned(),
          |reason| reason.category,
        );
        return Err(IoError::other(
          "Nitka apply".to_owned(),
          format!("revision {revision} did not settle ({category})"),
        ));
      }
    }
  }
}

fn apply_path(id: &str) -> Option<String> {
  let (epoch, counter) = id.strip_prefix("apply_")?.split_once('_')?;
  (epoch.len() == 32
    && counter.len() == 16
    && epoch
      .bytes()
      .chain(counter.bytes())
      .all(|byte| byte.is_ascii_hexdigit()))
  .then(|| format!("/v1/applies/{id}"))
}

async fn get<T: DeserializeOwned>(client: &Client, path: &str) -> IoResult<T> {
  let request = client.get(format!("http://localhost{path}")).force_close();
  tokio::time::timeout(REQUEST_TIMEOUT, async {
    let response =
      request.send().await.map_err(|err| retry(err.to_string()))?;
    decode(response, path, StatusCode::OK).await
  })
  .await
  .map_err(|_| retry(format!("request timed out: {path}")))?
}

async fn post<T: DeserializeOwned>(
  client: &Client,
  path: &str,
  body: &impl Serialize,
  success: StatusCode,
) -> IoResult<T> {
  let body = serde_json::to_vec(body)?;
  if body.len() > MAX_BODY_BYTES {
    return Err(IoError::invalid_input(
      "Nitka request",
      "encoded batch exceeds the 4 MiB limit",
    ));
  }
  let request = client
    .post(format!("http://localhost{path}"))
    .header("Content-Type", "application/json")
    .force_close();
  tokio::time::timeout(REQUEST_TIMEOUT, async {
    let response = request
      .send_body(body)
      .await
      .map_err(|err| retry(err.to_string()))?;
    decode(response, path, success).await
  })
  .await
  .map_err(|_| retry(format!("request timed out: {path}")))?
}

async fn decode<T: DeserializeOwned>(
  response: ClientResponse,
  path: &str,
  success: StatusCode,
) -> IoResult<T> {
  let status = response.status();
  if status == success {
    let bytes = response
      .body()
      .await
      .map_err(|err| retry(err.to_string()))?;
    let reply: Reply<T> =
      serde_json::from_slice(&bytes).map_err(|_| invalid_reply(path))?;
    if reply.api_version != API_VERSION {
      return Err(invalid_reply(path));
    }
    return Ok(reply.data);
  }

  let code = response
    .json::<ErrorReply>()
    .await
    .ok()
    .map(|reply| reply.error.code);
  let context = format!("Nitka {path}");
  let message =
    format!("HTTP {status} ({})", code.as_deref().unwrap_or("unknown"));
  match (status, code.as_deref()) {
    (
      StatusCode::CONFLICT,
      Some("stale_revision" | "stale_desired_revision"),
    )
    | (StatusCode::REQUEST_TIMEOUT, _)
    | (StatusCode::SERVICE_UNAVAILABLE, _)
    | (StatusCode::INTERNAL_SERVER_ERROR, _) => Err(IoError::with_context(
      context,
      io::Error::new(ErrorKind::WouldBlock, message),
    )),
    (StatusCode::NOT_FOUND, _) if path.starts_with("/v1/applies/") => {
      Err(retry("apply history no longer contains the admitted apply"))
    }
    _ => Err(IoError::other(context, message)),
  }
}

fn retry(message: impl Into<String>) -> IoError {
  IoError::with_context(
    "Nitka convergence",
    io::Error::new(ErrorKind::WouldBlock, message.into()),
  )
}

fn invalid_reply(path: &str) -> IoError {
  IoError::invalid_data(
    format!("Nitka {path}"),
    "invalid management API response".to_owned(),
  )
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::models::nitka_api::NitkaResourceKind;
  use serde_json::json;

  #[test]
  fn native_nitka_batch_preserves_other_owners_and_unmanaged_names() {
    let route = "ncproxy-111111111111111111111111111111111111111111111111";
    let foreign = "ncproxy-222222222222222222222222222222222222222222222222";
    let upstream = "ncproxy-333333333333333333333333333333333333333333333333";
    let inventory = serde_json::from_value(json!({
      "desired_revision": 5,
      "resources": [
        {"kind": "Route", "name": route, "owner": {"kind": "api", "id": "manual"}},
        {"kind": "Route", "name": foreign, "owner": {"kind": "yaml", "id": "static"}},
        {"kind": "Route", "name": "ncproxy-operator-managed", "owner": {"kind": "api", "id": "manual"}},
        {"kind": "Upstream", "name": upstream, "owner": {"kind": "api", "id": "manual"}}
      ]
    })).unwrap();
    let desired = [NitkaResource {
      kind: NitkaResourceKind::Upstream,
      name: upstream.to_owned(),
      spec: json!({"protocol": "http", "targets": []}),
    }];
    let batch =
      serde_json::to_value(plan_batch(&inventory, &desired).unwrap()).unwrap();
    assert_eq!(
      batch,
      json!({
        "api_version": 1,
        "expected_desired_revision": 5,
        "owner": {"kind": "api", "id": "manual"},
        "operations": [
          {"op": "upsert", "resource": {"kind": "Upstream", "name": upstream, "spec": {"protocol": "http", "targets": []}}},
          {"op": "delete", "key": {"kind": "Route", "name": route}}
        ]
      })
    );
  }
}
