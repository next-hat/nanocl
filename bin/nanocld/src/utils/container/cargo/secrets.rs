use std::{collections::HashSet, path::Path};

use bollard_next::{
  errors::Error as DockerError, models::ContainerInspectResponse,
  query_parameters::InspectContainerOptions,
};
use nanocl_error::io::{FromIo, IoError, IoResult};
use nanocl_stubs::cargo_spec::Config as DockerConfig;
use tokio::{
  fs,
  io::{AsyncBufReadExt, BufReader},
};

use crate::{
  models::{CargoRuntimeContext, CargoRuntimeError},
  utils::secret::env_name,
};

const SECRET_MOUNT: &str = "/opt/nanocl.io/secrets";
pub(super) const SECRET_BIND_SUFFIX: &str = ":/opt/nanocl.io/secrets:ro";
const CONTEXT: &str = "CargoSecretMaterialization";

async fn same_tls_file(current: &Path, prior: &Path) -> IoResult<bool> {
  let mut options = fs::OpenOptions::new();
  options
    .read(true)
    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
  let current = options.open(current).await?;
  let prior = options.open(prior).await?;
  let current_meta = current.metadata().await?;
  let prior_meta = prior.metadata().await?;
  if !current_meta.is_file()
    || !prior_meta.is_file()
    || current_meta.len() != prior_meta.len()
  {
    return Ok(false);
  }
  let mut current = BufReader::new(current);
  let mut prior = BufReader::new(prior);
  loop {
    let expected = current.fill_buf().await?;
    let mounted = prior.fill_buf().await?;
    if expected.is_empty() || mounted.is_empty() {
      return Ok(expected.is_empty() && mounted.is_empty());
    }
    let n = expected.len().min(mounted.len());
    if expected[..n] != mounted[..n] {
      return Ok(false);
    }
    current.consume(n);
    prior.consume(n);
  }
}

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
    if !names.remove(&name)
      || !file.file_type().await?.is_file()
      || !same_tls_file(&current.join(name), &file.path()).await?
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
  // Docker copies all defaults for an empty user environment. Otherwise it
  // appends the first image entry for each name absent from the growing list.
  let mut expected = if compiled.is_empty() {
    image_defaults.iter().collect::<Vec<_>>()
  } else {
    let mut names = compiled
      .iter()
      .map(|value| env_name(value))
      .collect::<HashSet<_>>();
    compiled
      .iter()
      .chain(
        image_defaults
          .iter()
          .filter(|value| names.insert(env_name(value))),
      )
      .collect()
  };
  let mut actual = actual.iter().collect::<Vec<_>>();
  expected.sort_unstable();
  actual.sort_unstable();
  expected == actual
}

fn matches_compiled_prefix(compiled: &[String], actual: &[String]) -> bool {
  // The compiler appends this reserved variable after all declared and
  // secret variables. Docker appends inherited image variables after it.
  let Some(last) = compiled.last() else {
    return false;
  };
  let Some(prefix) = actual.get(..compiled.len()) else {
    return false;
  };
  env_name(last) == "NANOCL_CARGO_INSTANCE"
    && prefix.last() == Some(last)
    && (compiled == prefix || same_environment(compiled, &[], prefix))
}

async fn environment_matches(
  observed: &ContainerInspectResponse,
  compiled: &[String],
  state: &CargoRuntimeContext,
) -> IoResult<bool> {
  let actual = observed
    .config
    .as_ref()
    .and_then(|cfg| cfg.env.as_deref())
    .unwrap_or_default();
  if matches_compiled_prefix(compiled, actual) {
    return Ok(true);
  }
  let Some(image) = observed.image.as_deref() else {
    return Ok(false);
  };
  // Other orderings and older layouts require the original image defaults.
  let image = match state.inner.docker_api.inspect_image(image).await {
    Ok(image) => image,
    Err(DockerError::DockerResponseServerError {
      status_code: 404, ..
    }) => return Ok(false),
    Err(error) => return Err(*error.map_err_context(|| CONTEXT)),
  };
  Ok(same_environment(
    compiled,
    image
      .config
      .as_ref()
      .and_then(|cfg| cfg.env.as_deref())
      .unwrap_or_default(),
    actual,
  ))
}

async fn materialization_matches(
  observed: &ContainerInspectResponse,
  desired: &DockerConfig,
  state: &CargoRuntimeContext,
) -> IoResult<bool> {
  if !environment_matches(
    observed,
    desired.env.as_deref().unwrap_or_default(),
    state,
  )
  .await?
  {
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
pub(super) async fn reusable_container(
  process_key: &str,
  desired: &DockerConfig,
  state: &CargoRuntimeContext,
) -> IoResult<Option<ContainerInspectResponse>> {
  let observed = state
    .inner
    .docker_api
    .inspect_container(process_key, None::<InspectContainerOptions>)
    .await;
  // Removal can have succeeded just before the daemon lost its database
  // attachment update. Reuse the same owned, idempotent deletion on retry.
  if super::docker_reports_missing(&observed) {
    return Ok(None);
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
  if super::running_for_readiness(&observed)
    || materialization_matches(&observed, desired, state).await?
  {
    return Ok(Some(observed));
  }
  if observed.state.as_ref().and_then(|state| state.running) != Some(false) {
    return Err(IoError::interrupted(
      CONTEXT,
      "An active Cargo container requires an owned secret refresh",
    ));
  }
  // An unchanged container can start after its image tag disappears. Prove
  // this slot's replacement image exists before discarding its writable layer.
  let image = desired.image.as_deref().ok_or_else(|| {
    IoError::invalid_data(
      "CargoReplacementImage",
      "Missing replacement container image",
    )
  })?;
  state
    .inner
    .docker_api
    .inspect_image(image)
    .await
    .map_err(|error| error.map_err_context(|| "CargoReplacementImage"))?;
  Ok(None)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn proves_unchanged_compiled_environment_without_the_image() {
    let compiled =
      ["TOKEN=current", "NANOCL_CARGO_INSTANCE=0"].map(str::to_owned);
    let actual = ["TOKEN=current", "NANOCL_CARGO_INSTANCE=0", "PATH=/bin"]
      .map(str::to_owned);
    assert!(matches_compiled_prefix(&compiled, &actual));
    let reordered = ["LIMIT=4", "TOKEN=current", "NANOCL_CARGO_INSTANCE=0"]
      .map(str::to_owned);
    let before_reorder = [
      "TOKEN=current",
      "LIMIT=4",
      "NANOCL_CARGO_INSTANCE=0",
      "PATH=/bin",
    ]
    .map(str::to_owned);
    assert!(matches_compiled_prefix(&reordered, &before_reorder));
    for stale in [
      ["TOKEN=old", "NANOCL_CARGO_INSTANCE=0", "PATH=/bin"],
      ["TOKEN=current", "REMOVED=old", "NANOCL_CARGO_INSTANCE=0"],
    ] {
      assert!(!matches_compiled_prefix(
        &compiled,
        &stale.map(str::to_owned)
      ));
    }
    // Without the compiler's delimiter a matching prefix cannot distinguish
    // an inherited image variable from a removed secret variable.
    assert!(!matches_compiled_prefix(&compiled[..1], &actual));
    assert!(!matches_compiled_prefix(&[], &actual));
  }

  #[test]
  fn compares_removed_secret_variables_and_image_defaults() {
    let image = ["BASE=image", "PATH=/bin", "PATH=/sbin"].map(str::to_owned);
    let compiled = ["BASE=secret"].map(str::to_owned);
    let actual = ["BASE=secret", "PATH=/bin"].map(str::to_owned);
    assert!(same_environment(&compiled, &image, &actual));
    assert!(same_environment(&[], &image, &image));
    assert!(!same_environment(&[], &image, &image[..2]));
    assert!(!same_environment(&[], &image, &actual));
    let removed = ["BASE=secret", "PATH=/bin", "OLD=value"].map(str::to_owned);
    assert!(!same_environment(&compiled, &image, &removed));
  }
}
