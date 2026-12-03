use std::{
  collections::{BTreeMap, BTreeSet},
  sync::{Arc, Mutex},
};

use nanocld_client::stubs::proxy::ResourceProxyRule;

#[derive(Default)]
struct ProposalRevision {
  revision: u64,
  active: usize,
}

type PendingProposals = Arc<Mutex<BTreeMap<String, ProposalRevision>>>;

/// Keep a name's revision only while a PUT can still publish an older result.
pub(crate) struct RuleProposal<'a> {
  name: &'a str,
  revision: u64,
  pending: PendingProposals,
}

impl RuleProposal<'_> {
  pub(crate) fn is_current(&self) -> bool {
    self.pending.lock().unwrap()[self.name].revision == self.revision
  }
}

impl Drop for RuleProposal<'_> {
  fn drop(&mut self) {
    let mut pending = self.pending.lock().unwrap();
    let entry = pending.get_mut(self.name).unwrap();
    entry.active -= 1;
    if entry.active == 0 {
      pending.remove(self.name);
    }
  }
}

/// Declarations accepted by this controller process, before nanocld publishes
/// their resource revision. Reconnects resolve these declarations again.
#[derive(Default)]
pub(crate) struct AcceptedRules {
  pub(crate) initialized: bool,
  /// Changes whenever a declaration or an observed dependency changes.
  pub(crate) generation: u64,
  pub(crate) dependency_epoch: u64,
  /// Destroy events awaiting reconciliation of every accepted consumer.
  pub(crate) pending_secret_deletions: BTreeSet<String>,
  pending_proposals: PendingProposals,
  rules: BTreeMap<String, ResourceProxyRule>,
  removed_before_init: BTreeSet<String>,
}

impl AcceptedRules {
  pub(crate) fn dependency_changed(&mut self) {
    self.generation = self.generation.wrapping_add(1);
    self.dependency_epoch = self.generation;
  }

  pub(crate) fn begin_proposal<'a>(&self, name: &'a str) -> RuleProposal<'a> {
    let mut pending = self.pending_proposals.lock().unwrap();
    let entry = pending.entry(name.to_owned()).or_default();
    entry.active += 1;
    RuleProposal {
      name,
      revision: entry.revision,
      pending: Arc::clone(&self.pending_proposals),
    }
  }

  fn supersede_proposals(&self, name: &str) {
    if let Some(entry) = self.pending_proposals.lock().unwrap().get_mut(name) {
      entry.revision = self.generation;
    }
  }

  pub(crate) fn apply(&mut self, name: String, rule: ResourceProxyRule) {
    self.removed_before_init.remove(&name);
    self.generation = self.generation.wrapping_add(1);
    self.supersede_proposals(&name);
    self.rules.insert(name, rule);
  }

  pub(crate) fn remove(&mut self, name: &str) {
    self.rules.remove(name);
    if !self.initialized {
      self.removed_before_init.insert(name.to_owned());
    }
    self.generation = self.generation.wrapping_add(1);
    self.supersede_proposals(name);
  }

  pub(crate) fn initialize(&mut self, rules: Vec<(String, ResourceProxyRule)>) {
    if self.initialized {
      return;
    }
    self.generation = self.generation.wrapping_add(1);
    for (name, rule) in rules {
      if self.removed_before_init.contains(&name)
        || self.rules.contains_key(&name)
      {
        continue;
      }
      self.supersede_proposals(&name);
      self.rules.insert(name, rule);
    }
    self.removed_before_init.clear();
    self.initialized = true;
  }

  pub(crate) fn iter(
    &self,
  ) -> impl Iterator<Item = (&String, &ResourceProxyRule)> {
    self.rules.iter()
  }

  pub(crate) fn snapshot(&self) -> Vec<(String, ResourceProxyRule)> {
    self
      .iter()
      .map(|(name, rule)| (name.clone(), rule.clone()))
      .collect()
  }

  pub(crate) fn get(&self, name: &str) -> Option<&ResourceProxyRule> {
    self.rules.get(name)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn rule(port: u16) -> ResourceProxyRule {
    serde_json::from_value(serde_json::json!({
      "Rules": [{
        "Domain": "recovery.test",
        "Network": "All",
        "Port": port,
        "Locations": [{
          "Path": "/",
          "Target": { "Url": "http://127.0.0.1:9000" }
        }]
      }]
    }))
    .unwrap()
  }

  fn assert_snapshot(
    actual: &AcceptedRules,
    expected: Vec<(String, ResourceProxyRule)>,
  ) {
    let actual = actual.snapshot();
    assert_eq!(actual.len(), expected.len());
    for ((name, rule), (expected_name, expected_rule)) in
      actual.into_iter().zip(expected)
    {
      assert_eq!(name, expected_name);
      assert_eq!(
        serde_json::to_value(rule).unwrap(),
        serde_json::to_value(expected_rule).unwrap()
      );
    }
  }

  #[test]
  fn proposal_revisions_expire_with_the_last_in_flight_put() {
    let mut rules = AcceptedRules::default();
    let old = rules.begin_proposal("same");
    let cancelled = rules.begin_proposal("same");
    drop(cancelled);
    rules.remove("other");
    assert!(old.is_current());
    rules.initialize(vec![("same".into(), rule(8080))]);
    assert!(!old.is_current());
    let current = rules.begin_proposal("same");
    drop(old);
    assert!(current.is_current());
    rules.remove("same");
    assert!(!current.is_current());
    drop(current);
    assert!(rules.pending_proposals.lock().unwrap().is_empty());
  }

  #[test]
  fn bootstrap_preserves_accepted_puts_and_deletes() {
    let mut rules = AcceptedRules::default();
    rules.apply("updated".into(), rule(8081));
    rules.remove("removed");
    assert_eq!(
      serde_json::to_value(rules.get("updated").unwrap()).unwrap(),
      serde_json::to_value(rule(8081)).unwrap()
    );
    assert!(rules.get("removed").is_none());
    rules.initialize(vec![
      ("updated".into(), rule(8080)),
      ("removed".into(), rule(8080)),
      ("existing".into(), rule(8080)),
    ]);
    assert_snapshot(
      &rules,
      vec![
        ("existing".into(), rule(8080)),
        ("updated".into(), rule(8081)),
      ],
    );
    // Reconnecting cannot replay a database snapshot predating a callback.
    rules.initialize(vec![("updated".into(), rule(8080))]);
    assert_eq!(
      serde_json::to_value(&rules.snapshot()[1].1).unwrap(),
      serde_json::to_value(rule(8081)).unwrap()
    );
  }

  #[test]
  fn later_callbacks_replace_bootstrap_tombstones_and_declarations() {
    let mut rules = AcceptedRules::default();
    rules.remove("restored");
    rules.apply("restored".into(), rule(8081));
    rules.initialize(vec![("restored".into(), rule(8080))]);
    assert_snapshot(&rules, vec![("restored".into(), rule(8081))]);
    rules.remove("restored");
    assert!(rules.snapshot().is_empty());
    assert!(rules.get("restored").is_none());
    // A publication-failure compensation callback is accepted normally.
    rules.apply("restored".into(), rule(8080));
    assert_snapshot(&rules, vec![("restored".into(), rule(8080))]);
  }

  #[test]
  fn callbacks_and_compensation_invalidate_prior_recovery_snapshots() {
    let mut rules = AcceptedRules::default();
    rules.initialize(vec![("rule".into(), rule(8080))]);
    let initial = rules.generation;
    rules.apply("rule".into(), rule(8081));
    assert_ne!(rules.generation, initial);
    let updated = rules.generation;
    rules.apply("rule".into(), rule(8080));
    assert_ne!(rules.generation, updated);
    let compensated = rules.generation;
    rules.remove("rule");
    assert_ne!(rules.generation, compensated);
    assert!(rules.snapshot().is_empty());
  }
}
