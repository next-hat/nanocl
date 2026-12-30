use crate::NanocldClient;
use nanocl_error::{http_client::HttpClientResult, io::IoError};
use nanocl_stubs::{
  resize::{ContainerResizeOptions, ContainerResizeResult},
  resource_key::ResourceKey,
};

impl NanocldClient {
  /// Update only the selected container limits across local Cargo replicas.
  pub async fn resize_cargo(
    &self,
    key: &str,
    options: &ContainerResizeOptions,
  ) -> HttpClientResult<ContainerResizeResult> {
    let key = key
      .parse::<ResourceKey>()
      .map_err(|e| IoError::invalid_input("Cargo key", &e.to_string()))?;
    self
      .resize_containers(&format!("/cargoes/{key}/resize"), options)
      .await
  }

  /// Update Job step limits without launching a new run.
  pub async fn resize_job(
    &self,
    name: &str,
    options: &ContainerResizeOptions,
  ) -> HttpClientResult<ContainerResizeResult> {
    if name.is_empty()
      || matches!(name, "." | "..")
      || name.chars().any(|c| c.is_whitespace() || c.is_control())
      || name.contains(['/', '?', '#', '%', '\\'])
    {
      return Err(
        IoError::invalid_input("Job resize", "Invalid Job name").into(),
      );
    }
    self
      .resize_containers(&format!("/jobs/{name}/resize"), options)
      .await
  }

  async fn resize_containers(
    &self,
    path: &str,
    options: &ContainerResizeOptions,
  ) -> HttpClientResult<ContainerResizeResult> {
    options
      .validate()
      .map_err(|e| IoError::invalid_input("Container resize", &e))?;
    let mut response = self
      .post(path)
      .await?
      .timeout(ntex::time::Millis::from_secs(120))
      .send_json(options)
      .await
      .map_err(|err| self.send_error(err))?;
    let status = response.status();
    crate::error::is_api_error(&mut response, &status).await?;
    let saved: ContainerResizeResult = Self::res_json(response).await?;
    if saved.spec_key.is_nil()
      || (options.verify_only && saved.spec_key != options.expected_spec_key)
      || saved.containers.len() != options.containers.len()
      || options
        .containers
        .iter()
        .zip(&saved.containers)
        .any(|(target, actual)| !target.matches(actual))
    {
      return Err(IoError::invalid_data("Container resize","Daemon did not confirm the requested limits. Inspect before retrying").into());
    }
    Ok(saved)
  }
}
