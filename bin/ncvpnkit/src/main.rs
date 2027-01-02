use std::str::FromStr;

use futures_util::StreamExt;

use nanocl_error::{
  http_client::HttpClientError,
  io::{FromIo, IoError, IoResult},
};

use vpnkitrc::stubs::*;

use nanocl_utils::logger;
use nanocld_client::NanocldClient;
use nanocld_client::stubs::resource::Resource;
use nanocld_client::stubs::system::{
  Event, EventActor, EventActorKind, NativeEventAction, ObjPsStatusKind,
};
use nanocld_client::stubs::{
  generic::{GenericClause, GenericFilter, NetworkKind},
  proxy::{ProxyRule, ProxyRuleStream, ProxyStreamProtocol, ResourceProxyRule},
};

mod vars;

/// Convert a Resource to a ProxyRule if the `Kind` is `ProxyRule`.
fn resource_to_proxy_rule(
  resource: &Resource,
) -> std::io::Result<ResourceProxyRule> {
  serde_json::from_value::<ResourceProxyRule>(resource.spec.data.clone())
    .map_err(|err| {
      std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("Unable to deserialize proxy rule: {err}"),
      )
    })
}

/// Apply vpnkit rule
async fn apply_rule(port: &VpnKitPort, vpnkit_client: &VpnKitRc) {
  if let Some(VpnKitProtocol::UNIX) = port.proto {
    log::info!(
      "Forwarding  {} - {} -> {}",
      port.proto.clone().unwrap_or_default(),
      port.out_path.clone().unwrap_or_default(),
      port.in_path.clone().unwrap_or_default(),
    );
    if let Err(err) = vpnkit_client.expose_pipe_path(port).await {
      log::error!("Error while creating the forwarding rule: {err}");
    }
  } else {
    log::info!(
      "Forwarding  {}  - {}:{} -> {}:{}",
      port.proto.clone().unwrap_or_default(),
      port.out_ip.clone().unwrap_or_default(),
      port.out_port.unwrap_or_default(),
      port.in_ip.clone().unwrap_or_default(),
      port.in_port.unwrap_or_default(),
    );
    if let Err(err) = vpnkit_client.expose_port(port).await {
      log::error!("Error while creating the forwarding rule: {err}");
    }
  }
}

/// Remove vpnkit rule
async fn remove_rule(port: &VpnKitPort, vpnkit_client: &VpnKitRc) {
  if let Some(VpnKitProtocol::UNIX) = port.proto {
    log::info!(
      "Backward {} - {} -> {}",
      port.proto.clone().unwrap_or_default(),
      port.out_path.clone().unwrap_or_default(),
      port.in_path.clone().unwrap_or_default(),
    );
    if let Err(err) = vpnkit_client.unexpose_pipe_path(port).await {
      log::error!("Error while removing the forwarding rule: {err}");
    }
  } else {
    log::info!(
      "Backward {}  - {}:{} -> {}:{}",
      port.proto.clone().unwrap_or_default(),
      port.out_ip.clone().unwrap_or_default(),
      port.out_port.unwrap_or_default(),
      port.in_ip.clone().unwrap_or_default(),
      port.in_port.unwrap_or_default(),
    );
    if let Err(err) = vpnkit_client.unexpose_port(port).await {
      log::error!("Error while removing the forwarding rule: {err}");
    }
  }
}

/// Convert a `ProxyRuleStream` to a `VpnKitPort`
fn rule_stream_to_vpnkit_port(rule_stream: &ProxyRuleStream) -> VpnKitPort {
  VpnKitPort {
    proto: match rule_stream.protocol {
      ProxyStreamProtocol::Tcp => Some(VpnKitProtocol::TCP),
      ProxyStreamProtocol::Udp => Some(VpnKitProtocol::UDP),
    },
    out_ip: Some("0.0.0.0".into()),
    out_port: Some(rule_stream.port.into()),
    in_ip: Some("127.0.0.1".into()),
    in_port: Some(rule_stream.port.into()),
    ..Default::default()
  }
}

const PROXY_KEY: &str = "system.ncproxy";
const PROXY_KIND: &str = "ncproxy.io/rule";

fn proxy_running(status: ObjPsStatusKind, running: usize) -> bool {
  running > 0
    && matches!(status, ObjPsStatusKind::Start | ObjPsStatusKind::Updating)
}

async fn forward_streams(
  rules: ResourceProxyRule,
  enable: bool,
  vpnkit_client: &VpnKitRc,
) {
  for rule in rules.rules {
    if let ProxyRule::Stream(stream) = rule
      && matches!(stream.network, NetworkKind::All | NetworkKind::Public)
    {
      let port = rule_stream_to_vpnkit_port(&stream);
      if enable {
        apply_rule(&port, vpnkit_client).await;
      } else {
        remove_rule(&port, vpnkit_client).await;
      }
    }
  }
}

/// The daemon socket is independent of the optional proxy. Refresh the
/// forwarding rules on subscription and when the proxy starts or stops.
async fn sync_proxy(
  nanocl_client: &NanocldClient,
  vpnkit_client: &VpnKitRc,
  defaults: &[VpnKitPort],
  active: &mut bool,
) -> IoResult<()> {
  let running = match nanocl_client.inspect_cargo(PROXY_KEY).await {
    Ok(cargo) => proxy_running(cargo.status.actual, cargo.instance_running),
    Err(HttpClientError::HttpError(err)) if err.status.as_u16() == 404 => false,
    Err(err) => return Err(err.into()),
  };
  if running == *active {
    return Ok(());
  }
  for port in defaults {
    if running {
      apply_rule(port, vpnkit_client).await;
    } else {
      remove_rule(port, vpnkit_client).await;
    }
  }
  let mut filter = GenericFilter::new()
    .r#where("kind", GenericClause::Eq(PROXY_KIND.into()))
    .limit(100);
  filter.order_by = Some(vec!["key asc".to_owned()]);
  loop {
    let resources = nanocl_client.list_resource(Some(&filter)).await?;
    for resource in &resources {
      forward_streams(
        resource_to_proxy_rule(resource)?,
        running,
        vpnkit_client,
      )
      .await;
    }
    if resources.len() < 100 {
      break;
    }
    filter = filter.r#where(
      "key",
      GenericClause::Gt(resources.last().unwrap().spec.resource_key.clone()),
    );
  }
  *active = running;
  Ok(())
}

fn is_proxy_rule(actor: &EventActor) -> bool {
  actor.kind == EventActorKind::Resource
    && actor
      .attributes
      .as_ref()
      .and_then(|a| a.get("Kind"))
      .and_then(|v| v.as_str())
      == Some(PROXY_KIND)
}

async fn on_event(
  event: &Event,
  nanocl_client: &NanocldClient,
  vpnkit_client: &VpnKitRc,
  defaults: &[VpnKitPort],
  active: &mut bool,
) -> IoResult<()> {
  let Some(actor) = &event.actor else {
    return Ok(());
  };
  if actor.kind == EventActorKind::Cargo
    && actor.key.as_deref() == Some(PROXY_KEY)
  {
    return sync_proxy(nanocl_client, vpnkit_client, defaults, active).await;
  }
  if !*active || !is_proxy_rule(actor) {
    return Ok(());
  }
  match NativeEventAction::from_str(&event.action)? {
    NativeEventAction::Create | NativeEventAction::Update => {
      let key = actor.key.as_deref().unwrap_or_default();
      let resource = nanocl_client.inspect_resource(key).await?;
      forward_streams(resource_to_proxy_rule(&resource)?, true, vpnkit_client)
        .await;
    }
    NativeEventAction::Destroy => {
      let spec = actor
        .attributes
        .as_ref()
        .and_then(|a| a.get("Spec"))
        .cloned()
        .ok_or_else(|| {
          IoError::invalid_data("Resource spec", "attribute not found")
        })?;
      let resource = serde_json::from_value::<ResourceProxyRule>(spec)
        .map_err(|err| err.map_err_context(|| PROXY_KIND))?;
      forward_streams(resource, false, vpnkit_client).await;
    }
    _ => {}
  }
  Ok(())
}

#[ntex::main]
async fn main() -> std::io::Result<()> {
  logger::enable_logger("ncvpnkit");
  log::info!(
    "ncvpnkit_{}_{}_v{}:{}",
    vars::ARCH,
    vars::CHANNEL,
    vars::VERSION,
    vars::COMMIT_ID
  );
  let user_home = match std::env::var("USER_HOME") {
    Err(err) => {
      log::error!("Unable to get USER_HOME env variable: {err}");
      std::process::exit(1);
    }
    Ok(user_home) => user_home,
  };
  let vpnkit_client = VpnKitRc::connect_uds("/run/host-services/backend.sock");
  let nanocl_client = NanocldClient::connect_with_unix_default();
  let proxy_default = [
    VpnKitPort {
      proto: Some(VpnKitProtocol::TCP),
      out_ip: Some("0.0.0.0".into()),
      out_port: Some(80),
      in_ip: Some("127.0.0.1".into()),
      in_port: Some(80),
      ..Default::default()
    },
    VpnKitPort {
      proto: Some(VpnKitProtocol::TCP),
      out_ip: Some("0.0.0.0".into()),
      out_port: Some(443),
      in_ip: Some("127.0.0.1".into()),
      in_port: Some(443),
      ..Default::default()
    },
  ];
  let nanocld_unix_default = VpnKitPort {
    proto: Some(VpnKitProtocol::UNIX),
    out_path: Some(format!("{user_home}/.nanocl/run/nanocl.sock")),
    in_path: Some("/run/guest-services/nanocl/nanocl.sock".into()),
    ..Default::default()
  };
  let mut proxy_active = false;
  loop {
    log::info!("Subscribing to nanocl daemon events..");
    match nanocl_client.watch_events(None).await {
      Err(err) => {
        log::warn!("Unable to Subscribe to nanocl daemon events: {err}");
      }
      Ok(mut stream) => {
        log::info!("Subscribed to nanocl daemon events");
        apply_rule(&nanocld_unix_default, &vpnkit_client).await;
        if let Err(err) = sync_proxy(
          &nanocl_client,
          &vpnkit_client,
          &proxy_default,
          &mut proxy_active,
        )
        .await
        {
          log::error!("{err}");
        }
        while let Some(event) = stream.next().await {
          let event = match event {
            Err(err) => {
              log::warn!("Unable to get event: {err}");
              continue;
            }
            Ok(event) => event,
          };
          if let Err(err) = on_event(
            &event,
            &nanocl_client,
            &vpnkit_client,
            &proxy_default,
            &mut proxy_active,
          )
          .await
          {
            log::error!("{err}");
          }
        }
      }
    }
    log::warn!("Retrying to subscribe in 2 seconds");
    ntex::time::sleep(std::time::Duration::from_secs(2)).await;
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn desktop_forwarding_requires_a_running_proxy_and_proxy_rules() {
    assert!(!proxy_running(ObjPsStatusKind::Create, 0));
    assert!(!proxy_running(ObjPsStatusKind::Start, 0));
    assert!(proxy_running(ObjPsStatusKind::Start, 1));
    assert!(proxy_running(ObjPsStatusKind::Updating, 2));
    assert!(!proxy_running(ObjPsStatusKind::Stop, 1));
    assert!(!proxy_running(ObjPsStatusKind::Destroy, 0));
    let mut actor = EventActor {
      kind: EventActorKind::Resource,
      key: Some("example".into()),
      attributes: Some(serde_json::json!({"Kind": "ncdns.io/rule"})),
    };
    assert!(!is_proxy_rule(&actor));
    actor.attributes = Some(serde_json::json!({"Kind": "ncproxy.io/rule"}));
    assert!(is_proxy_rule(&actor));
    actor.kind = EventActorKind::Cargo;
    assert!(!is_proxy_rule(&actor));
  }
}
