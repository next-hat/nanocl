use std::collections::{HashMap, HashSet};

use nanocl_error::io::{IoError, IoResult};
use nanocl_stubs::{node::CargoReplicaTask, process::Process};

use crate::{
  models::CargoReplicaProcessRole,
  utils::container::cargo_compiler::{
    LABEL_CONTAINER, LABEL_ESSENTIAL, LABEL_REPLICA, LABEL_REPLICA_ORDINAL,
    LABEL_ROLE,
  },
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct CargoProcessIdentity {
  pub(super) replica_key: uuid::Uuid,
  pub(super) ordinal: i32,
  pub(super) role: CargoReplicaProcessRole,
  pub(super) container_name: String,
  pub(super) essential: bool,
}

pub(super) fn replica_ordinal(task: &CargoReplicaTask) -> IoResult<u32> {
  u32::try_from(task.ordinal).map_err(|_| {
    IoError::other(
      "CargoRuntime",
      &format!(
        "Cargo replica {} has invalid negative ordinal {}",
        task.key, task.ordinal
      ),
    )
  })
}

pub(super) fn process_identity(
  process: &Process,
) -> IoResult<CargoProcessIdentity> {
  let labels = process
    .data
    .config
    .as_ref()
    .and_then(|config| config.labels.as_ref())
    .ok_or_else(|| {
      IoError::other(
        "CargoRuntimeIdentity",
        &format!("Cargo process {} has no Docker labels", process.key),
      )
    })?;
  let value = |label: &str| {
    labels
      .get(label)
      .filter(|value| !value.is_empty())
      .ok_or_else(|| {
        IoError::other(
          "CargoRuntimeIdentity",
          &format!("Cargo process {} is missing label {label}", process.key),
        )
      })
  };
  let replica_key =
    value(LABEL_REPLICA)?
      .parse::<uuid::Uuid>()
      .map_err(|error| {
        IoError::other(
          "CargoRuntimeIdentity",
          &format!(
            "Cargo process {} has invalid replica UUID: {error}",
            process.key
          ),
        )
      })?;
  let ordinal =
    value(LABEL_REPLICA_ORDINAL)?
      .parse::<i32>()
      .map_err(|error| {
        IoError::other(
          "CargoRuntimeIdentity",
          &format!(
            "Cargo process {} has invalid replica ordinal: {error}",
            process.key
          ),
        )
      })?;
  let role = value(LABEL_ROLE)?.parse::<CargoReplicaProcessRole>()?;
  let container_name = value(LABEL_CONTAINER)?.clone();
  let essential = value(LABEL_ESSENTIAL)?.parse::<bool>().map_err(|error| {
    IoError::other(
      "CargoRuntimeIdentity",
      &format!(
        "Cargo process {} has invalid essential label: {error}",
        process.key
      ),
    )
  })?;
  Ok(CargoProcessIdentity {
    replica_key,
    ordinal,
    role,
    container_name,
    essential,
  })
}

pub(super) fn validate_observed_identities(
  cargo_key: &str,
  spec_key: uuid::Uuid,
  carried: &crate::models::CreationSpecs,
  requested: &[CargoReplicaTask],
  processes: &[Process],
  local_node: &str,
) -> IoResult<()> {
  let requested = requested
    .iter()
    .map(|replica| (replica.key, replica.ordinal))
    .collect::<HashMap<_, _>>();
  let mut observed = HashSet::new();
  for process in processes {
    let identity = process_identity(process)?;
    if !observed.insert((
      identity.replica_key,
      identity.role,
      identity.container_name.clone(),
    )) {
      return Err(IoError::other(
        "CargoRuntimeIdentity",
        &format!(
          "Cargo {cargo_key:?} has duplicate observed {:?} process {:?} for replica {}",
          identity.role, identity.container_name, identity.replica_key
        ),
      ));
    }
    let Some(expected_ordinal) = requested.get(&identity.replica_key) else {
      continue;
    };
    let labels = process
      .data
      .config
      .as_ref()
      .and_then(|config| config.labels.as_ref());
    let creation_spec = labels.and_then(|labels| labels.get(super::LABEL_SPEC));
    let has_operation_identity = labels.is_some_and(|labels| {
      [
        super::LABEL_INCARNATION,
        super::LABEL_SPEC,
        super::LABEL_OPERATION,
      ]
      .iter()
      .any(|key| labels.contains_key(*key))
    });
    // A failed update can leave old mappings attached after the desired spec
    // changed. Starting those processes must not report the new spec as ready.
    // Bootstrap processes predate operation labels and retain their existing path.
    if is_rollout_process_name(&process.name)
      || (has_operation_identity
        && creation_spec.and_then(|value| value.parse::<uuid::Uuid>().ok())
          != Some(super::resize::creation_spec(process, spec_key, carried)))
    {
      return Err(IoError::other(
        "CargoRuntimeIdentity",
        "Cargo start cannot reuse a rollout process or a process from another specification; retry the update",
      ));
    }
    if identity.ordinal != *expected_ordinal {
      return Err(IoError::other(
        "CargoRuntimeIdentity",
        &format!(
          "Cargo {cargo_key:?} replica {} was requested with ordinal {} but process {} declares ordinal {}",
          identity.replica_key, expected_ordinal, process.key, identity.ordinal
        ),
      ));
    }
    if process.node_name != local_node {
      return Err(IoError::other(
        "CargoRuntimeIdentity",
        &format!(
          "Cargo {cargo_key:?} replica {} is requested on node {local_node:?} but process {} is observed on node {:?}",
          identity.replica_key, process.key, process.node_name
        ),
      ));
    }
  }
  Ok(())
}

pub(crate) fn is_candidate_process_name(name: &str) -> bool {
  name.ends_with(".candidate.c")
}

pub(crate) fn is_retained_process_name(name: &str) -> bool {
  name.ends_with(".tmp.c")
}

pub(crate) fn is_rollout_process_name(name: &str) -> bool {
  is_candidate_process_name(name) || is_retained_process_name(name)
}

#[cfg(test)]
mod tests {
  use std::collections::HashMap;

  use bollard_next::models::{
    ContainerConfig, ContainerInspectResponse, ContainerState,
  };
  use nanocl_stubs::process::{Process, ProcessKind};

  use super::*;

  fn labelled_process() -> Process {
    Process {
      key: "docker-id".to_owned(),
      created_at: chrono::Utc::now().naive_utc(),
      updated_at: chrono::Utc::now().naive_utc(),
      name: "global.api-r7-app-test.c".to_owned(),
      kind: ProcessKind::Cargo,
      node_name: "node-a".to_owned(),
      kind_key: "global.api".to_owned(),
      ip_address: None,
      data: ContainerInspectResponse {
        config: Some(ContainerConfig {
          labels: Some(HashMap::from([
            (
              LABEL_REPLICA.to_owned(),
              "9bb4a315-c6c6-4200-bb79-08e66c42e2bd".to_owned(),
            ),
            (LABEL_REPLICA_ORDINAL.to_owned(), "7".to_owned()),
            (LABEL_ROLE.to_owned(), "app".to_owned()),
            (LABEL_CONTAINER.to_owned(), "api".to_owned()),
            (LABEL_ESSENTIAL.to_owned(), "true".to_owned()),
          ])),
          ..Default::default()
        }),
        state: Some(ContainerState {
          running: Some(true),
          ..Default::default()
        }),
        ..Default::default()
      },
    }
  }

  #[test]
  fn container_resize_creation_labels_only_follow_exact_retained_ids() {
    let mut process = labelled_process();
    let identity = process_identity(&process).unwrap();
    let requested = [CargoReplicaTask {
      key: identity.replica_key,
      ordinal: identity.ordinal,
    }];
    let earlier = uuid::Uuid::from_u128(42);
    let current = uuid::Uuid::from_u128(43);
    process
      .data
      .config
      .as_mut()
      .unwrap()
      .labels
      .as_mut()
      .unwrap()
      .insert(super::super::LABEL_SPEC.into(), earlier.to_string());
    let carried = HashMap::from([(process.key.clone(), earlier)]);
    let check = |p: &Process| {
      validate_observed_identities(
        "global.api",
        current,
        &carried,
        &requested,
        std::slice::from_ref(p),
        "node-a",
      )
    };
    check(&process).unwrap();
    process.key = "replacement".into();
    assert!(check(&process).is_err());
  }

  #[test]
  fn cargo_start_rejects_old_spec_and_rollout_processes() {
    let spec = uuid::Uuid::new_v4();
    let mut process = labelled_process();
    let replica = process_identity(&process).unwrap();
    let requested = [CargoReplicaTask {
      key: replica.replica_key,
      ordinal: replica.ordinal,
    }];
    let validate = |process: &Process| {
      validate_observed_identities(
        "global.api",
        spec,
        &Default::default(),
        &requested,
        std::slice::from_ref(process),
        "node-a",
      )
    };
    // Untouched installer runtimes have no operation labels.
    assert!(validate(&process).is_ok());
    process
      .data
      .config
      .as_mut()
      .unwrap()
      .labels
      .as_mut()
      .unwrap()
      .extend([
        (
          super::super::LABEL_INCARNATION.to_owned(),
          uuid::Uuid::new_v4().to_string(),
        ),
        (
          super::super::LABEL_OPERATION.to_owned(),
          uuid::Uuid::new_v4().to_string(),
        ),
        (super::super::LABEL_SPEC.to_owned(), spec.to_string()),
      ]);
    assert!(validate(&process).is_ok());
    for stale in [uuid::Uuid::new_v4().to_string(), "invalid".to_owned()] {
      process
        .data
        .config
        .as_mut()
        .unwrap()
        .labels
        .as_mut()
        .unwrap()
        .insert(super::super::LABEL_SPEC.to_owned(), stale);
      assert!(validate(&process).is_err());
    }
    process
      .data
      .config
      .as_mut()
      .unwrap()
      .labels
      .as_mut()
      .unwrap()
      .insert(super::super::LABEL_SPEC.to_owned(), spec.to_string());
    for name in ["global.api-r7.tmp.c", "global.api-r7.candidate.c"] {
      process.name = name.to_owned();
      assert!(validate(&process).is_err());
    }
    process.name = "global.api-r7.c".to_owned();
    process
      .data
      .config
      .as_mut()
      .unwrap()
      .labels
      .as_mut()
      .unwrap()
      .remove(super::super::LABEL_SPEC);
    assert!(validate(&process).is_err());
  }

  #[test]
  fn observed_process_identity_uses_canonical_replica_labels() {
    let identity = process_identity(&labelled_process()).unwrap();
    assert_eq!(
      identity.replica_key,
      uuid::Uuid::parse_str("9bb4a315-c6c6-4200-bb79-08e66c42e2bd").unwrap()
    );
    assert_eq!(identity.ordinal, 7);
    assert_eq!(identity.role, CargoReplicaProcessRole::App);
    assert_eq!(identity.container_name, "api");
    assert!(identity.essential);
  }

  #[test]
  fn rollout_name_classification_requires_reserved_lifecycle_suffixes() {
    for name in [
      "tmp-production.foo-r0-abc123.c",
      "candidate-team.foo-r0-abc123.c",
      "init-services.foo-r0-abc123.c",
      "global.foo-r0-tmp-candidate-init-abc123.c",
      "global.foo-r0-abc123.init.c",
    ] {
      assert!(
        !is_candidate_process_name(name),
        "unexpected candidate: {name}"
      );
      assert!(
        !is_retained_process_name(name),
        "unexpected retained: {name}"
      );
      assert!(!is_rollout_process_name(name), "unexpected rollout: {name}");
    }

    for name in [
      "global.foo-r0-abc123.candidate.c",
      "global.foo-r0-abc123.init.candidate.c",
    ] {
      assert!(is_candidate_process_name(name));
      assert!(!is_retained_process_name(name));
      assert!(is_rollout_process_name(name));
    }

    for name in [
      "global.foo-r0-abc123.tmp.c",
      "global.foo-r0-abc123.init.tmp.c",
    ] {
      assert!(!is_candidate_process_name(name));
      assert!(is_retained_process_name(name));
      assert!(is_rollout_process_name(name));
    }
  }

  #[test]
  fn process_role_labels_remain_authoritative_across_lifecycle_suffixes() {
    let mut leading_init = labelled_process();
    leading_init.name = "init-services.foo-r0-abc123.c".to_owned();
    assert_eq!(
      process_identity(&leading_init).unwrap().role,
      CargoReplicaProcessRole::App
    );
    assert!(!is_rollout_process_name(&leading_init.name));

    for (name, candidate, retained) in [
      ("global.foo-r0-abc123.init.candidate.c", true, false),
      ("global.foo-r0-abc123.init.tmp.c", false, true),
    ] {
      let mut process = labelled_process();
      process.name = name.to_owned();
      process
        .data
        .config
        .as_mut()
        .unwrap()
        .labels
        .as_mut()
        .unwrap()
        .insert(LABEL_ROLE.to_owned(), "init".to_owned());

      assert_eq!(
        process_identity(&process).unwrap().role,
        CargoReplicaProcessRole::Init
      );
      assert_eq!(is_candidate_process_name(name), candidate);
      assert_eq!(is_retained_process_name(name), retained);
    }
  }

  #[test]
  fn missing_replica_identity_is_an_internal_error() {
    let mut process = labelled_process();
    process
      .data
      .config
      .as_mut()
      .unwrap()
      .labels
      .as_mut()
      .unwrap()
      .remove(LABEL_REPLICA);
    let error = process_identity(&process).unwrap_err();
    assert_eq!(error.inner.kind(), std::io::ErrorKind::Other);
    assert!(error.to_string().contains(LABEL_REPLICA));
  }
}
