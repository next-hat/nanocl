use std::collections::BTreeSet;

use nanocl_error::io::{FromIo, IoError, IoResult};

use nanocld_client::{
  NanocldClient,
  stubs::{
    generic::{GenericClause, GenericFilter},
    proxy::{
      LocationTarget, ProxyRule, ProxySsl, ResourceProxyRule, StreamTarget,
    },
    resource::{Resource, ResourcePartial},
  },
};

use crate::{models::SystemStateRef, vars};

pub(crate) fn workload_target_key(
  name: &str,
  namespace: &str,
  kind: &str,
) -> IoResult<String> {
  let key =
    nanocld_client::stubs::resource_key::ResourceKey::new(name, namespace)
      .map_err(|err| {
        IoError::invalid_input("Workload key", &err.to_string())
      })?;
  Ok(format!("{key}.{kind}"))
}

pub(crate) async fn list_all(
  client: &NanocldClient,
) -> IoResult<Vec<Resource>> {
  const PAGE_SIZE: usize = 100;
  let mut resources = Vec::new();
  let mut last_key = None;
  loop {
    let mut filter = GenericFilter::new()
      .limit(PAGE_SIZE)
      .r#where("kind", GenericClause::Eq(vars::RULE_KEY.to_owned()));
    filter.order_by = Some(vec!["key asc".to_owned()]);
    if let Some(key) = last_key {
      filter = filter.r#where("key", GenericClause::Gt(key));
    }
    let page = client.list_resource(Some(&filter)).await.map_err(|err| {
      err.map_err_context(|| "Unable to list ncproxy resources from nanocld")
    })?;
    let count = page.len();
    last_key = page
      .last()
      .map(|resource| resource.spec.resource_key.clone());
    resources.extend(page);
    if count < PAGE_SIZE {
      return Ok(resources);
    }
  }
}

pub(crate) fn tls_secrets(
  rule: &ResourceProxyRule,
) -> impl Iterator<Item = &str> {
  rule.rules.iter().flat_map(|rule| {
    let (listener, locations) = match rule {
      ProxyRule::Http(http) => (&http.ssl, http.locations.as_slice()),
      ProxyRule::Stream(stream) => (&stream.ssl, &[][..]),
    };
    let upstreams =
      locations
        .iter()
        .filter_map(|location| match &location.target {
          LocationTarget::Upstream(target) => target.ssl.as_ref(),
          _ => None,
        });
    listener
      .iter()
      .chain(upstreams)
      .filter_map(|ssl| match ssl {
        ProxySsl::Secret(name) => Some(name.as_str()),
        ProxySsl::Config(_) => None,
      })
  })
}

pub(crate) fn targets_workload(rule: &ResourceProxyRule, key: &str) -> bool {
  rule.rules.iter().any(|entry| match entry {
    ProxyRule::Http(http) => http.locations.iter().any(|location| {
      matches!(&location.target, LocationTarget::Upstream(target) if target.key == key)
    }),
    ProxyRule::Stream(stream) => {
      matches!(&stream.target, StreamTarget::Upstream(target) if target.key == key)
    }
  })
}

pub(crate) fn serialize(
  data: &serde_json::Value,
) -> IoResult<ResourceProxyRule> {
  let resource = serde_json::from_value::<ResourceProxyRule>(data.clone())
    .map_err(|err| {
      err.map_err_context(|| "Unable to serialize ResourceProxyRule")
    })?;
  Ok(resource)
}

pub(crate) async fn refresh_rule(
  name: &str,
  mut deleted_secret: Option<&str>,
  state: &SystemStateRef,
) -> IoResult<()> {
  let observed_epoch = state.accepted_rules.lock().await.dependency_epoch;
  loop {
    let (generation, current) = {
      let accepted = state.accepted_rules.lock().await;
      if accepted.dependency_epoch != observed_epoch {
        // A newer event superseded this deletion hint. Resolve current data.
        deleted_secret = None;
      }
      (accepted.generation, accepted.get(name).cloned())
    };
    let Some(current) = current else {
      return Ok(());
    };
    if super::nginx::add_rule_if_current(
      name,
      &current,
      generation,
      state,
      deleted_secret,
    )
    .await?
    {
      return Ok(());
    }
  }
}

/// Bootstrap persisted declarations once, then resolve the declarations this
/// controller has accepted. Callbacks precede database publication, so a fresh
/// database snapshot on reconnect could undo an already accepted update.
pub(crate) async fn initialize_rules(state: &SystemStateRef) -> IoResult<()> {
  let needs_bootstrap = !state.accepted_rules.lock().await.initialized;
  if needs_bootstrap {
    let resources = list_all(&state.client).await?;
    let rules = resources
      .into_iter()
      .map(|resource| {
        let resource: ResourcePartial = resource.into();
        let rule = serialize(&resource.data)?;
        Ok::<_, IoError>((resource.name, rule))
      })
      .collect::<IoResult<Vec<_>>>()?;
    let _guard = state.config_lock.lock().await;
    state.accepted_rules.lock().await.initialize(rules);
  }
  Ok(())
}

pub(crate) async fn rebuild_all_rules(
  state: &SystemStateRef,
  retry: &mut BTreeSet<String>,
) -> IoResult<()> {
  initialize_rules(state).await?;
  let (generation, rules) = {
    let accepted = state.accepted_rules.lock().await;
    (accepted.generation, accepted.snapshot())
  };
  super::nginx::rebuild_rules(&rules, generation, state, retry).await
}

#[cfg(test)]
mod tests {
  use super::{targets_workload, workload_target_key};

  #[test]
  fn workload_events_match_accepted_http_and_stream_targets() {
    let rule = serde_json::from_value(serde_json::json!({"Rules": [
      {"Network": "All", "Locations": [
        {"Path": "/", "Target": {"Key": "global.api.c", "Port": 8080}},
        {"Path": "/literal", "Target": {"Url": "http://global.other.c"}}
      ]},
      {"Protocol": "Tcp", "Port": 443, "Network": "Local",
       "Target": {"Key": "private.database.v", "Port": 443}}
    ]}))
    .unwrap();
    assert!(targets_workload(&rule, "global.api.c"));
    assert!(targets_workload(&rule, "private.database.v"));
    assert!(!targets_workload(&rule, "private.api.c"));
    assert!(!targets_workload(&rule, "global.other.c"));
  }

  #[test]
  fn workload_target_keys_use_the_expected_kind_suffix() {
    assert_eq!(
      workload_target_key("api", "global", "c").unwrap(),
      "global.api.c"
    );
    assert_eq!(
      workload_target_key("db", "private", "v").unwrap(),
      "private.db.v"
    );
  }
}
