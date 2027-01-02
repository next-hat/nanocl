use std::{collections::BTreeSet, time::Duration};

use futures_util::{StreamExt, future::ready};
use nanocl_error::{
  http_client::HttpClientError,
  io::{FromIo, IoResult},
};
use nanocl_utils::logger;
use nanocld_client::{
  NanocldClient,
  stubs::{
    generic::{GenericClause, GenericFilter, NetworkKind},
    proxy::{ProxyRule, ProxyStreamProtocol, ResourceProxyRule},
    system::{Event, EventActor, EventActorKind, ObjPsStatusKind},
  },
};
use vpnkitrc::stubs::{VpnKitPort, VpnKitProtocol, VpnKitRc};

mod models;
mod vars;

use models::ProxyPort;

const PROXY_KEY: &str = "system.ncproxy";
const PROXY_KIND: &str = "ncproxy.io/rule";
const RETRY_DELAY: Duration = Duration::from_secs(2);
const FORWARD_CHECK_INTERVAL: Duration = Duration::from_secs(60);

fn proxy_running(status: ObjPsStatusKind, running: usize) -> bool {
  running > 0
    && matches!(status, ObjPsStatusKind::Start | ObjPsStatusKind::Updating)
}

fn stream_ports(rules: ResourceProxyRule) -> impl Iterator<Item = ProxyPort> {
  rules.rules.into_iter().filter_map(|rule| {
    let ProxyRule::Stream(stream) = rule else {
      return None;
    };
    if !matches!(stream.network, NetworkKind::All | NetworkKind::Public) {
      return None;
    }
    Some(match stream.protocol {
      ProxyStreamProtocol::Tcp => ProxyPort::Tcp(stream.port),
      ProxyStreamProtocol::Udp => ProxyPort::Udp(stream.port),
    })
  })
}

/// Read the entire declaration before changing any forwarding rules.
async fn desired_ports(
  client: &NanocldClient,
) -> IoResult<BTreeSet<ProxyPort>> {
  let running = match client.inspect_cargo(PROXY_KEY).await {
    Ok(cargo) => proxy_running(cargo.status.actual, cargo.instance_running),
    Err(HttpClientError::HttpError(err)) if err.status.as_u16() == 404 => false,
    Err(err) => return Err(err.into()),
  };
  if !running {
    return Ok(BTreeSet::new());
  }
  let mut ports = BTreeSet::from([ProxyPort::Tcp(80), ProxyPort::Tcp(443)]);
  let mut filter = GenericFilter::new()
    .r#where("kind", GenericClause::Eq(PROXY_KIND.into()))
    .limit(100);
  filter.order_by = Some(vec!["key asc".to_owned()]);
  loop {
    let resources = client.list_resource(Some(&filter)).await?;
    let count = resources.len();
    if let Some(last) = resources.last() {
      filter = filter
        .r#where("key", GenericClause::Gt(last.spec.resource_key.clone()));
    }
    for resource in resources {
      let rules =
        serde_json::from_value(resource.spec.data).map_err(|err| {
          err.map_err_context(|| "Unable to deserialize proxy rule")
        })?;
      ports.extend(stream_ports(rules));
    }
    if count < 100 {
      return Ok(ports);
    }
  }
}

/// Compare the desired ports with VPNKit on every subscription. Keep track
/// of successful changes even if another port fails during the same pass.
/// Only a complete pass returns the full set to check while idle.
async fn reconcile_ports(
  managed: &mut BTreeSet<ProxyPort>,
  desired: BTreeSet<ProxyPort>,
  current: &BTreeSet<ProxyPort>,
  mut change: impl AsyncFnMut(ProxyPort, bool) -> std::io::Result<()>,
) -> IoResult<BTreeSet<ProxyPort>> {
  let mut failure = None;
  let candidates = managed.union(&desired).copied().collect::<Vec<_>>();
  for port in candidates {
    let enable = desired.contains(&port);
    let present = current.contains(&port);
    if !present {
      managed.remove(&port);
    }
    // An identical forward can already belong to another application.
    // Only a successful expose by this helper establishes ownership.
    if enable == present {
      continue;
    }
    if let Err(err) = change(port, enable).await {
      log::error!("Unable to set forwarding for {port:?} to {enable}: {err}");
      failure.get_or_insert(err);
      continue;
    }
    if enable {
      managed.insert(port);
    } else {
      managed.remove(&port);
    }
  }
  match failure {
    Some(err) => Err(err.into()),
    None => Ok(desired),
  }
}

fn socket_present(forwards: &[VpnKitPort], socket: &VpnKitPort) -> bool {
  forwards.iter().any(|port| {
    matches!(port.proto, Some(VpnKitProtocol::UNIX))
      && port.in_path == socket.in_path
      && port.out_path == socket.out_path
  })
}

// A forward supplied by another application can satisfy a rule without
// being ours to remove. Idle checks must still notice if it disappears.
fn intact_forwards(
  last_desired: Option<BTreeSet<ProxyPort>>,
  current: &BTreeSet<ProxyPort>,
) -> Option<BTreeSet<ProxyPort>> {
  last_desired.filter(|ports| ports.is_subset(current))
}

async fn sync_forwards(
  client: &NanocldClient,
  vpnkit: &VpnKitRc,
  socket: &VpnKitPort,
  managed: &mut BTreeSet<ProxyPort>,
  last_desired: Option<BTreeSet<ProxyPort>>,
) -> IoResult<BTreeSet<ProxyPort>> {
  // Keep the daemon socket independent of proxy state, even when listing
  // forwards or loading the proxy rules fails.
  let forwards = vpnkit.list().await;
  let socket_result = if forwards
    .as_ref()
    .is_ok_and(|ports| socket_present(ports, socket))
  {
    Ok(())
  } else {
    vpnkit.expose_pipe_path(socket).await
  };
  let current = forwards?
    .iter()
    .filter_map(ProxyPort::from_forward)
    .collect();
  if let Some(ports) = intact_forwards(last_desired, &current) {
    socket_result?;
    return Ok(ports);
  }
  let desired = desired_ports(client).await?;
  let verified =
    reconcile_ports(managed, desired, &current, async |port, enable| {
      let forward = port.into();
      if enable {
        vpnkit.expose_port(&forward).await
      } else {
        vpnkit.unexpose_port(&forward).await
      }
    })
    .await?;
  socket_result?;
  Ok(verified)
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

fn affects_proxy(actor: &EventActor, action: &str) -> bool {
  (actor.kind == EventActorKind::Cargo
    && actor.key.as_deref() == Some(PROXY_KEY))
    || (is_proxy_rule(actor)
      && matches!(action, "create" | "update" | "destroy"))
}

fn should_sync(event: &Event) -> bool {
  // An inventory refresh can restore the running instance count without
  // changing the Cargo status or emitting another Cargo event.
  event.is_process_inventory_sync()
    || event
      .actor
      .as_ref()
      .is_some_and(|actor| affects_proxy(actor, &event.action))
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
  let nanocld_unix_default = VpnKitPort {
    proto: Some(VpnKitProtocol::UNIX),
    out_path: Some(format!("{user_home}/.nanocl/run/nanocl.sock")),
    in_path: Some("/run/guest-services/nanocl/nanocl.sock".into()),
    ..Default::default()
  };
  let mut managed = BTreeSet::new();
  loop {
    match nanocl_client.watch_events(None).await {
      Err(err) => {
        log::warn!("Unable to subscribe to nanocl daemon events: {err}")
      }
      Ok(stream) => {
        let mut last_desired = None;
        let mut events = stream.filter(|result| {
          ready(match result {
            Ok(event) => should_sync(event),
            Err(_) => true,
          })
        });
        loop {
          let result = sync_forwards(
            &nanocl_client,
            &vpnkit_client,
            &nanocld_unix_default,
            &mut managed,
            last_desired.take(),
          )
          .await;
          let delay = match &result {
            Ok(_) => FORWARD_CHECK_INTERVAL,
            Err(err) => {
              log::warn!("Unable to synchronize VPNKit forwards: {err}");
              RETRY_DELAY
            }
          };
          match ntex::time::timeout(delay, events.next()).await {
            // Only reuse a successful declaration on quiet intervals.
            // Events, failures and resubscriptions reload the proxy rules.
            Err(_) => last_desired = result.ok(),
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(err))) => {
              log::warn!("Unable to read daemon events: {err}");
              break;
            }
            Ok(None) => break,
          }
        }
      }
    }
    ntex::time::sleep(RETRY_DELAY).await;
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use ProxyPort::{Tcp, Udp};

  #[test]
  fn inventory_sync_refreshes_proxy_without_a_cargo_transition() {
    let mut event: Event = serde_json::from_value(serde_json::json!({
      "Key": "00000000-0000-0000-0000-000000000000",
      "CreatedAt": "2026-01-01T00:00:00Z",
      "ExpiresAt": "2026-01-01T01:00:00Z",
      "ReportingNode": "node",
      "ReportingController": "nanocl.io/core",
      "Kind": "normal",
      "Action": "update",
      "Reason": "state_sync",
      "Actor": {"Kind": EventActorKind::Process}
    }))
    .unwrap();
    assert!(should_sync(&event));
    event.actor.as_mut().unwrap().key = Some("unrelated-container".into());
    assert!(!should_sync(&event));
    event.actor.as_mut().unwrap().key = None;
    event.reason = "health_status".into();
    assert!(!should_sync(&event));
  }

  #[test]
  fn daemon_socket_check_requires_both_unix_paths() {
    let socket = VpnKitPort {
      proto: Some(VpnKitProtocol::UNIX),
      in_path: Some("/guest/nanocl.sock".into()),
      out_path: Some("/host/nanocl.sock".into()),
      ..Default::default()
    };
    assert!(!socket_present(&[], &socket));
    assert!(socket_present(std::slice::from_ref(&socket), &socket));
    let mut other = socket.clone();
    other.in_path = Some("/guest/other.sock".into());
    assert!(!socket_present(&[other], &socket));
    let mut other = socket.clone();
    other.out_path = Some("/host/other.sock".into());
    assert!(!socket_present(&[other], &socket));
    let mut other = socket.clone();
    other.proto = Some(VpnKitProtocol::TCP);
    assert!(!socket_present(&[other], &socket));
  }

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
    for action in ["create", "update", "destroy"] {
      assert!(affects_proxy(&actor, action));
    }
    assert!(!affects_proxy(&actor, "starting"));
    actor.kind = EventActorKind::Cargo;
    assert!(!is_proxy_rule(&actor));
    assert!(!affects_proxy(&actor, "start"));
    actor.key = Some(PROXY_KEY.into());
    assert!(affects_proxy(&actor, "start"));
    assert!(affects_proxy(&actor, "stop"));
  }

  #[test]
  fn public_streams_match_only_the_expected_forward() {
    let rule = |network, protocol| {
      serde_json::json!({
        "Network": network, "Protocol": protocol, "Port": 8080,
        "Target": {"Uri": "127.0.0.1:8081"}
      })
    };
    let rules = serde_json::from_value(serde_json::json!({"Rules": [
      rule("All", "Tcp"), rule("Public", "Udp"), rule("Local", "Tcp"),
      rule("Internal", "Udp")
    ]}))
    .unwrap();
    assert_eq!(
      stream_ports(rules).collect::<Vec<_>>(),
      [Tcp(8080), Udp(8080)]
    );
    for port in [Tcp(8080), Udp(8080)] {
      let mut forward = VpnKitPort::from(port);
      assert_eq!(ProxyPort::from_forward(&forward), Some(port));
      forward.in_port = Some(8081);
      assert_eq!(ProxyPort::from_forward(&forward), None);
      forward.in_port = forward.out_port;
      forward.in_ip = Some("192.0.2.10".into());
      assert_eq!(ProxyPort::from_forward(&forward), None);
    }
  }

  #[ntex::test]
  async fn reconnect_repairs_lost_ports_and_releases_deleted_streams() {
    let mut managed = BTreeSet::from([Tcp(80), Tcp(443), Udp(5353)]);
    let desired = BTreeSet::from([Tcp(80), Tcp(443), Udp(9000)]);
    let current = BTreeSet::from([Tcp(443), Udp(5353), Tcp(9000)]);
    let mut changes = Vec::new();
    reconcile_ports(
      &mut managed,
      desired.clone(),
      &current,
      async |port, enable| {
        changes.push((port, enable));
        Ok(())
      },
    )
    .await
    .unwrap();
    assert_eq!(
      changes,
      [(Tcp(80), true), (Udp(5353), false), (Udp(9000), true)]
    );
    assert_eq!(managed, desired);
    reconcile_ports(&mut managed, desired.clone(), &desired, async |_, _| {
      panic!("unchanged ports must not be forwarded twice")
    })
    .await
    .unwrap();
  }

  #[ntex::test]
  async fn existing_forwards_are_not_claimed_or_released() {
    let mut managed = BTreeSet::new();
    let existing = BTreeSet::from([Tcp(80), Udp(9000)]);
    let desired = BTreeSet::from([Tcp(80), Tcp(443), Udp(9000)]);
    let mut changes = Vec::new();
    reconcile_ports(
      &mut managed,
      desired.clone(),
      &existing,
      async |port, enable| {
        changes.push((port, enable));
        Ok(())
      },
    )
    .await
    .unwrap();
    assert_eq!(managed, BTreeSet::from([Tcp(443)]));
    reconcile_ports(
      &mut managed,
      BTreeSet::new(),
      &desired,
      async |port, enable| {
        changes.push((port, enable));
        Ok(())
      },
    )
    .await
    .unwrap();
    assert_eq!(changes, [(Tcp(443), true), (Tcp(443), false)]);
    assert!(managed.is_empty());
  }

  #[ntex::test]
  async fn a_missing_external_forward_is_repaired_on_idle_check() {
    let mut managed = BTreeSet::new();
    let desired = BTreeSet::from([Tcp(80), Udp(9000)]);
    let verified =
      reconcile_ports(&mut managed, desired.clone(), &desired, async |_, _| {
        panic!("both ports are already forwarded")
      })
      .await
      .unwrap();
    assert!(managed.is_empty());
    assert_eq!(verified, desired);

    let remaining = BTreeSet::from([Udp(9000)]);
    assert!(intact_forwards(None, &desired).is_none());
    let intact = intact_forwards(Some(verified), &desired);
    assert_eq!(intact.as_ref(), Some(&desired));
    assert!(intact_forwards(intact, &remaining).is_none());
    let mut changes = Vec::new();
    reconcile_ports(&mut managed, desired, &remaining, async |port, enable| {
      changes.push((port, enable));
      Ok(())
    })
    .await
    .unwrap();
    assert_eq!(changes, [(Tcp(80), true)]);
    assert_eq!(managed, BTreeSet::from([Tcp(80)]));
  }

  #[ntex::test]
  async fn partial_start_and_stop_are_retried_without_a_status_change() {
    let mut managed = BTreeSet::new();
    let desired = BTreeSet::from([Tcp(80), Tcp(443)]);
    let empty = BTreeSet::new();
    let fail_http = async |port: ProxyPort, _| {
      if port == Tcp(80) {
        return Err(std::io::Error::other("temporary vpnkit failure"));
      }
      Ok(())
    };
    assert!(
      reconcile_ports(&mut managed, desired.clone(), &empty, fail_http)
        .await
        .is_err()
    );
    assert_eq!(managed, BTreeSet::from([Tcp(443)]));
    let observed = managed.clone();
    let mut changes = Vec::new();
    reconcile_ports(
      &mut managed,
      desired.clone(),
      &observed,
      async |port, enable| {
        changes.push((port, enable));
        Ok(())
      },
    )
    .await
    .unwrap();
    assert_eq!(changes, [(Tcp(80), true)]);
    assert_eq!(managed, desired);

    assert!(
      reconcile_ports(&mut managed, empty.clone(), &desired, fail_http)
        .await
        .is_err()
    );
    assert_eq!(managed, BTreeSet::from([Tcp(80)]));
    let observed = managed.clone();
    changes.clear();
    reconcile_ports(&mut managed, empty, &observed, async |port, enable| {
      changes.push((port, enable));
      Ok(())
    })
    .await
    .unwrap();
    assert_eq!(changes, [(Tcp(80), false)]);
    assert!(managed.is_empty());
  }

  #[ntex::test]
  async fn a_stop_after_a_partial_start_releases_the_successful_port() {
    let mut managed = BTreeSet::new();
    let desired = BTreeSet::from([Tcp(80), Tcp(443)]);
    let start = reconcile_ports(
      &mut managed,
      desired,
      &BTreeSet::new(),
      async |port, _| match port {
        Tcp(443) => Err(std::io::Error::other("port in use")),
        _ => Ok(()),
      },
    )
    .await;
    assert!(start.is_err());
    let mut changes = Vec::new();
    reconcile_ports(
      &mut managed,
      BTreeSet::new(),
      &BTreeSet::from([Tcp(80), Tcp(9000)]),
      async |port, enable| {
        changes.push((port, enable));
        Ok(())
      },
    )
    .await
    .unwrap();
    assert_eq!(changes, [(Tcp(80), false)]);
    assert!(managed.is_empty());
  }
}
