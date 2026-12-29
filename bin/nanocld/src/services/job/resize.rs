use crate::{models::SystemState, tasks};
use nanocl_error::http::HttpResult;
use nanocl_stubs::{process::ProcessKind, resize::ContainerResizeOptions};
use ntex::web;

/// Change Job limits without replacing containers. Partial Docker changes are possible on error.
#[cfg_attr(feature = "dev", utoipa::path(
  post, tag = "Jobs", path = "/jobs/{name}/resize",
  request_body = ContainerResizeOptions,
  params(("name" = String, Path, description = "Job name")),
  responses(
    (status = 200, description = "Saved limits and number of verified live containers", body = nanocl_stubs::resize::ContainerResizeResult),
    (status = 400, description = "Invalid limits", body = crate::services::openapi::ApiError),
    (status = 404, description = "Missing Job", body = crate::services::openapi::ApiError),
    (status = 409, description = "Stale request, operation conflict or unconfirmed Docker limits", body = crate::services::openapi::ApiError),
    (status = 500, description = "Resize or persistence failed, inspect limits before retrying", body = crate::services::openapi::ApiError),
    (status = 504, description = "Timeout, inspect limits before retrying", body = crate::services::openapi::ApiError),
  ),
))]
pub async fn resize_job(
  state: &SystemState,
  _request_state: (),
  path: web::types::Path<(String, String)>,
  payload: web::types::Json<ContainerResizeOptions>,
) -> HttpResult<web::HttpResponse> {
  let result = tasks::resize::execute(
    ProcessKind::Job,
    path.1.clone(),
    payload.into_inner(),
    state,
  )
  .await
  .map_err(crate::services::vm::lifecycle::lifecycle_error)?;
  Ok(web::HttpResponse::Ok().json(&result))
}
