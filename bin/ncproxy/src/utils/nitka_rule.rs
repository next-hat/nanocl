use std::{
  collections::{BTreeMap, BTreeSet, btree_map::Entry},
  fmt::Write,
  net::{IpAddr, Ipv4Addr, SocketAddr},
};

use nanocl_error::io::{FromIo, IoError, IoResult};
use nanocld_client::{NanocldClient, stubs::resource_key::ResourceKey};
use openssl::sha::Sha256;
use serde_json::{Value, json};

use crate::models::{
  nitka_api::{
    NITKA_ID_BYTES, NITKA_RESOURCE_PREFIX, NitkaResource, NitkaResourceKind,
  },
  nitka_rule::{HttpCargoRule, HttpCargoTarget},
};

use super::rule::{get_local_node, serving_cargo_addresses};

pub(crate) fn parse(data: &Value) -> IoResult<HttpCargoRule> {
  let mut rule: HttpCargoRule = serde_json::from_value(data.clone())
    .map_err(|error| error.map_err_context(|| "HTTP Cargo rule"))?;
  let HttpCargoTarget::Cargo { key, port } = &rule.target;
  key.parse::<ResourceKey>().map_err(|error| {
    IoError::invalid_input("HTTP Cargo target key", &error.to_string())
  })?;
  if *port == 0 || rule.bind.port() == 0 {
    return Err(IoError::invalid_input(
      "HTTP Cargo rule",
      "Listener and Cargo ports must be nonzero",
    ));
  }
  if matches!(rule.bind, SocketAddr::V6(bind) if bind.scope_id() != 0) {
    return Err(IoError::invalid_input(
      "HTTP Cargo rule",
      "The listener bind cannot include an IPv6 scope ID",
    ));
  }
  if !valid_proxy_ip(rule.bind.ip()) {
    return Err(IoError::invalid_input(
      "HTTP Cargo rule bind",
      "Expected a unicast or wildcard listener address",
    ));
  }
  rule.hostname = normalize_host(&rule.hostname).ok_or_else(|| {
    IoError::invalid_input(
      "HTTP Cargo rule hostname",
      "Expected an exact ASCII DNS name or IP address without a port",
    )
  })?;
  if !rule.path_prefix.starts_with('/')
    || rule.path_prefix.contains("//")
    || rule
      .path_prefix
      .split('/')
      .any(|segment| matches!(segment, "." | ".."))
    || !rule
      .path_prefix
      .bytes()
      .all(|byte| byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte))
  {
    return Err(IoError::invalid_input(
      "HTTP Cargo rule path prefix",
      "Expected an absolute path using unreserved URL characters",
    ));
  }
  if rule.path_prefix.len() > 1 && rule.path_prefix.ends_with('/') {
    rule.path_prefix.pop();
  }
  Ok(rule)
}

fn valid_proxy_ip(ip: IpAddr) -> bool {
  ip.to_canonical() == ip
    && !ip.is_multicast()
    && ip != IpAddr::V4(Ipv4Addr::BROADCAST)
}

fn normalize_host(host: &str) -> Option<String> {
  let literal = host
    .strip_prefix('[')
    .and_then(|host| host.strip_suffix(']'))
    .unwrap_or(host);
  if let Ok(ip) = literal.parse::<IpAddr>() {
    return Some(ip.to_string());
  }

  let host = host.strip_suffix('.').unwrap_or(host);
  let last_label = host.rsplit('.').next()?;
  // URL parsers interpret a numeric final label as an IPv4 candidate.
  if host.len() > 253
    || last_label.bytes().all(|byte| byte.is_ascii_digit())
    || last_label
      .to_ascii_lowercase()
      .strip_prefix("0x")
      .is_some_and(|digits| digits.bytes().all(|byte| byte.is_ascii_hexdigit()))
    || !host.split('.').all(|label| {
      let bytes = label.as_bytes();
      bytes.len() <= 63
        && bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.last().is_some_and(u8::is_ascii_alphanumeric)
        && bytes
          .iter()
          .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
    })
  {
    return None;
  }
  Some(host.to_ascii_lowercase())
}

pub(crate) async fn compile(
  rules: &BTreeMap<String, HttpCargoRule>,
  client: &NanocldClient,
) -> IoResult<Vec<NitkaResource>> {
  if rules.is_empty() {
    return Ok(Vec::new());
  }
  let local_node = get_local_node(client).await?;
  let mut cargoes = BTreeMap::new();
  let mut listeners = BTreeSet::new();
  let mut desired = Vec::new();
  for (name, rule) in rules {
    let HttpCargoTarget::Cargo { key, .. } = &rule.target;
    let addresses = match cargoes.entry(key.as_str()) {
      Entry::Occupied(entry) => entry.into_mut(),
      Entry::Vacant(entry) => {
        entry.insert(resolve_cargo(client, key, &local_node).await?)
      }
    };
    let bind = rule.bind.to_string();
    let listener_name = resource_name("listener", &bind);
    if listeners.insert(rule.bind) {
      desired.push(NitkaResource {
        kind: NitkaResourceKind::Listener,
        name: listener_name.clone(),
        spec: json!({
          "bind": {"type": "tcp", "address": bind},
          "handler": {"type": "http", "behavior": "proxy"},
          "transport": {"mode": "plain"}
        }),
      });
    }
    desired.extend(translate(name, rule, &listener_name, addresses));
  }
  Ok(desired)
}

async fn resolve_cargo(
  client: &NanocldClient,
  key: &str,
  local_node: &str,
) -> IoResult<Vec<IpAddr>> {
  // Inspect can return 404 for a missing status row as well as a missing
  // Cargo. Only a successful inventory may produce empty membership.
  let cargo = client.inspect_cargo(key).await.map_err(|error| {
    error.map_err_context(|| format!("Unable to inspect Cargo {key}"))
  })?;
  serving_cargo_addresses(&cargo, local_node)
    .into_iter()
    .map(|address| {
      address
        .parse::<IpAddr>()
        .ok()
        .filter(|ip| valid_proxy_ip(*ip) && !ip.is_unspecified())
        .ok_or_else(|| {
          IoError::invalid_data(
            "Cargo address",
            &format!("Cargo {key} reported invalid address {address}"),
          )
        })
    })
    .collect()
}

fn translate(
  name: &str,
  rule: &HttpCargoRule,
  listener_name: &str,
  addresses: &[IpAddr],
) -> [NitkaResource; 3] {
  let server = resource_name("server", name);
  let route = resource_name("route", name);
  let upstream = resource_name("upstream", name);
  let HttpCargoTarget::Cargo { port, .. } = rule.target;
  let mut targets: Vec<_> = addresses
    .iter()
    .map(|ip| {
      let address = SocketAddr::new(*ip, port).to_string();
      (resource_name("target", &address), address)
    })
    .collect();
  targets.sort_unstable();
  let targets: Vec<_> = targets
    .into_iter()
    .map(|(id, address)| {
      json!({"id": id, "endpoint": {"type": "tcp", "address": address}})
    })
    .collect();
  // Named Nitka servers require a canonical HTTPS origin even on a
  // plaintext listener. This metadata does not enable inbound TLS.
  let canonical_origin = if rule.hostname.contains(':') {
    format!("https://[{}]", rule.hostname)
  } else {
    format!("https://{}", rule.hostname)
  };
  [
    NitkaResource {
      kind: NitkaResourceKind::Server,
      name: server,
      spec: json!({
        "hosts": [rule.hostname],
        "listeners": [listener_name],
        "routes": [route],
        "canonical_origin": canonical_origin
      }),
    },
    NitkaResource {
      kind: NitkaResourceKind::Route,
      name: route,
      spec: json!({
        "match": {"path_prefix": rule.path_prefix},
        "behavior": {"upstream": upstream, "auth": {"type": "none"}}
      }),
    },
    NitkaResource {
      kind: NitkaResourceKind::Upstream,
      name: upstream,
      spec: json!({
        "protocol": "http",
        "transport": {"mode": "plain"},
        "targets": targets
      }),
    },
  ]
}

fn resource_name(purpose: &str, key: &str) -> String {
  let mut digest = Sha256::new();
  for part in ["api/manual", "nanocl-native-http-v1", purpose, key] {
    digest.update(&(part.len() as u64).to_be_bytes());
    digest.update(part.as_bytes());
  }
  let mut name = NITKA_RESOURCE_PREFIX.to_owned();
  // The canonical API limits a name to 64 characters.
  for byte in &digest.finish()[..NITKA_ID_BYTES] {
    write!(name, "{byte:02x}").expect("writing to a String cannot fail");
  }
  name
}

#[cfg(test)]
mod tests {
  use super::*;

  fn data() -> Value {
    json!({
      "Bind": "127.0.0.1:8080",
      "Hostname": "Cargo.Test",
      "Target": {"Kind": "Cargo", "Key": "team.dev.api", "Port": 9000}
    })
  }

  #[test]
  fn native_rule_compiles_numeric_and_empty_cargo_membership() {
    let rule = parse(&data()).unwrap();
    let desired = translate(
      "team.dev.route",
      &rule,
      "listener",
      &["192.0.2.1".parse().unwrap(), "2001:db8::1".parse().unwrap()],
    );
    let [server, route, upstream] = desired;
    assert_eq!(server.spec["hosts"], json!(["cargo.test"]));
    assert_eq!(server.spec["canonical_origin"], "https://cargo.test");
    assert_eq!(server.spec["routes"][0], route.name);
    assert_eq!(route.spec["match"]["path_prefix"], "/");
    assert_eq!(route.spec["behavior"]["upstream"], upstream.name);
    let targets = upstream.spec["targets"].as_array().unwrap();
    let addresses: BTreeSet<_> = targets
      .iter()
      .map(|target| target["endpoint"]["address"].as_str().unwrap())
      .collect();
    assert_eq!(
      addresses,
      BTreeSet::from(["192.0.2.1:9000", "[2001:db8::1]:9000"])
    );
    let [_, _, empty] = translate("team.dev.route", &rule, "listener", &[]);
    assert_eq!(upstream.name, empty.name);
    assert_eq!(empty.spec["targets"], json!([]));
  }

  #[test]
  fn native_rule_identity_uses_full_resource_name_and_kind() {
    let key = "team.dev.route";
    let id = resource_name("route", key);
    assert_eq!(id, resource_name("route", key));
    assert_ne!(id, resource_name("server", key));
    assert_ne!(id, resource_name("route", "other.dev.route"));
    assert_eq!(id.len(), NITKA_RESOURCE_PREFIX.len() + NITKA_ID_BYTES * 2);
  }

  #[test]
  fn native_rule_rejects_invalid_or_unimplemented_fields() {
    for (field, value) in [
      ("Bind", json!("127.0.0.1:0")),
      ("Bind", json!("[::ffff:127.0.0.1]:8080")),
      ("Bind", json!("224.0.0.1:8080")),
      ("Bind", json!("255.255.255.255:8080")),
      ("Hostname", json!("*.test")),
      ("PathPrefix", json!("/api/../admin")),
      ("Tls", json!("certificate")),
      (
        "Target",
        json!({"Kind": "Cargo", "Key": "api", "Port": 9000}),
      ),
      (
        "Target",
        json!({"Kind": "Cargo", "Key": "global.api", "Port": 0}),
      ),
    ] {
      let mut data = data();
      data[field] = value;
      assert!(parse(&data).is_err(), "accepted invalid {field}");
    }
  }
}
