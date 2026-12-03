use std::{collections::HashSet, path::Path};

use bollard_next::{
  errors::Error as DockerError, models::ContainerInspectResponse,
  query_parameters::InspectContainerOptions,
};
use nanocl_error::io::{FromIo, IoError, IoResult};
use nanocl_stubs::cargo_spec::Config as DockerConfig;
use tokio::fs;

use crate::{
  models::{CargoRuntimeContext, CargoRuntimeError},
  utils::secret::env_name,
};

const SECRET_MOUNT: &str = "/opt/nanocl.io/secrets";
pub(super) const SECRET_BIND_SUFFIX: &str = ":/opt/nanocl.io/secrets:ro";
const CONTEXT: &str = "CargoSecretMaterialization";

/// Compare only files in a prior daemon-created attempt directory. A missing
/// directory or a removed optional CA is a change, as is a byte change.
async fn same_tls_files(current: &Path, prior: &Path) -> IoResult<bool> {
  if prior.file_name().is_none() || prior.parent() != current.parent() {
    return Ok(false);
  }
  match fs::symlink_metadata(prior).await {
    Ok(metadata) if metadata.is_dir() => {}
    Ok(_) => return Ok(false),
    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
      return Ok(false);
    }
    Err(error) => return Err(error.into()),
  }
  let mut expected = fs::read_dir(current).await?;
  let mut names = HashSet::new();
  while let Some(file) = expected.next_entry().await? {
    names.insert(file.file_name());
  }
  let mut mounted = fs::read_dir(prior).await?;
  while let Some(file) = mounted.next_entry().await? {
    let name = file.file_name();
    if !names.remove(&name) || !file.file_type().await?.is_file() {
      return Ok(false);
    }
    let expected = fs::read(current.join(name)).await?;
    if file.metadata().await?.len() != expected.len() as u64
      || fs::read(file.path()).await? != expected
    {
      return Ok(false);
    }
  }
  Ok(names.is_empty())
}

fn same_environment(
  compiled: &[String],
  image_defaults: &[String],
  actual: &[String],
) -> bool {
  let explicit = compiled
    .iter()
    .map(|value| env_name(value))
    .collect::<HashSet<_>>();
  let mut expected = compiled
    .iter()
    .chain(
      image_defaults
        .iter()
        .filter(|value| !explicit.contains(env_name(value))),
    )
    .collect::<Vec<_>>();
  let mut actual = actual.iter().collect::<Vec<_>>();
  expected.sort_unstable();
  actual.sort_unstable();
  expected == actual
}

async fn materialization_matches(
  observed: &ContainerInspectResponse,
  desired: &DockerConfig,
  state: &CargoRuntimeContext,
) -> IoResult<bool> {
  let Some(image) = observed.image.as_deref() else {
    return Ok(false);
  };
  // Docker persists image defaults alongside explicit variables. Merging
  // from the immutable image ID also detects variables removed by rotation.
  let image = match state.inner.docker_api.inspect_image(image).await {
    Ok(image) => image,
    Err(DockerError::DockerResponseServerError {
      status_code: 404, ..
    }) => return Ok(false),
    Err(error) => return Err(*error.map_err_context(|| CONTEXT)),
  };
  if !same_environment(
    desired.env.as_deref().unwrap_or_default(),
    image
      .config
      .as_ref()
      .and_then(|cfg| cfg.env.as_deref())
      .unwrap_or_default(),
    observed
      .config
      .as_ref()
      .and_then(|cfg| cfg.env.as_deref())
      .unwrap_or_default(),
  ) {
    return Ok(false);
  }

  let current = desired
    .host_config
    .as_ref()
    .and_then(|host| host.binds.as_ref())
    .and_then(|binds| binds.last())
    .and_then(|bind| bind.strip_suffix(SECRET_BIND_SUFFIX))
    .ok_or_else(|| {
      IoError::invalid_data(CONTEXT, "Missing compiled Cargo secret mount")
    })?;
  let prior = observed
    .mounts
    .iter()
    .flatten()
    .find(|mount| {
      mount.destination.as_deref() == Some(SECRET_MOUNT)
        && mount.rw == Some(false)
    })
    .and_then(|mount| mount.source.as_deref());
  match prior {
    Some(prior) => same_tls_files(Path::new(current), Path::new(prior))
      .await
      .map_err(|error| IoError::with_context(CONTEXT, error.inner)),
    None => Ok(false),
  }
}

/// A stopped stale slot can be replaced individually. Running generations
/// retain the update path's candidate/retained rollback guarantees.
pub(super) async fn can_reuse(
  process_key: &str,
  desired: &DockerConfig,
  state: &CargoRuntimeContext,
) -> IoResult<bool> {
  let observed = state
    .inner
    .docker_api
    .inspect_container(process_key, None::<InspectContainerOptions>)
    .await;
  // Removal can have succeeded just before the daemon lost its database
  // attachment update. Reuse the same owned, idempotent deletion on retry.
  if super::docker_reports_missing(&observed) {
    return Ok(false);
  }
  let observed = observed.map_err(|error| {
    CargoRuntimeError::candidate(error.map_err_context(|| CONTEXT))
  })?;
  if observed.id.as_deref() != Some(process_key) {
    return Err(IoError::invalid_data(
      CONTEXT,
      "Docker returned a different Cargo container identity",
    ));
  }
  if materialization_matches(&observed, desired, state).await? {
    return Ok(true);
  }
  if observed.state.as_ref().and_then(|state| state.running) != Some(false) {
    return Err(IoError::interrupted(
      CONTEXT,
      "An active Cargo container requires an owned secret refresh",
    ));
  }
  Ok(false)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn compares_removed_secret_variables_and_image_defaults() {
    let image = ["BASE=image", "PATH=/bin", "PATH=/sbin"].map(str::to_owned);
    let compiled = ["BASE=secret"].map(str::to_owned);
    let actual = ["PATH=/sbin", "BASE=secret", "PATH=/bin"].map(str::to_owned);
    assert!(same_environment(&compiled, &image, &actual));
    assert!(!same_environment(&[], &image, &actual));
    let removed = ["BASE=secret", "PATH=/bin", "PATH=/sbin", "OLD=value"]
      .map(str::to_owned);
    assert!(!same_environment(&compiled, &image, &removed));
  }
}
