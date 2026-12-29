use ntex::web;

pub mod count;
pub mod create;
pub mod delete;
pub mod history;
pub mod inspect;
pub mod list;
pub mod resize;
pub mod runs;

pub use count::*;
pub use create::*;
pub use delete::*;
pub use history::*;
pub use inspect::*;
pub use list::*;
pub use resize::*;
pub use runs::*;

pub fn ntex_config(
  config: &mut web::ServiceConfig<crate::models::SystemState>,
) {
  config.service(
    web::resource("/jobs/{name}/resize")
      .route(web::post().to_with_state(resize_job)),
  );
  config.service(
    web::resource("/jobs")
      .name("list_job")
      .guard(web::guard::Get())
      .to_with_state(list_job),
  );
  config.service(
    web::resource("/jobs")
      .name("create_job")
      .guard(web::guard::Post())
      .to_with_state(create_job),
  );
  config.service(
    web::resource("/jobs/{name}")
      .name("delete_job")
      .guard(web::guard::Delete())
      .to_with_state(delete_job),
  );
  config.service(
    web::resource("/jobs/{name}/inspect")
      .name("inspect_job")
      .guard(web::guard::Get())
      .to_with_state(inspect_job),
  );
  config.service(
    web::resource("/jobs/{name}/histories")
      .name("list_job_history")
      .guard(web::guard::Get())
      .to_with_state(list_job_history),
  );
  config.service(
    web::resource("/jobs/{name}/histories/{id}")
      .name("inspect_job_history")
      .guard(web::guard::Get())
      .to_with_state(inspect_job_history),
  );
  config.service(
    web::resource("/jobs/{name}/histories/{id}/revert")
      .name("revert_job")
      .guard(web::guard::Patch())
      .to_with_state(revert_job),
  );
  config.service(
    web::resource("/jobs/{name}/runs")
      .name("list_job_runs")
      .guard(web::guard::Get())
      .to_with_state(list_job_runs),
  );
  config.service(
    web::resource("/jobs/{name}/runs/{run}")
      .name("inspect_job_run")
      .guard(web::guard::Get())
      .to_with_state(inspect_job_run),
  );
  config.service(
    web::resource("/jobs/count")
      .name("count_job")
      .guard(web::guard::Get())
      .to_with_state(count_job),
  );
}

#[cfg(test)]
mod tests {
  use nanocl_stubs::job::{Job, JobSummary};
  use ntex::http;

  use crate::utils::tests::*;

  const ENDPOINT: &str = "/jobs";

  #[ntex::test]
  async fn list_jobs() {
    let system = gen_default_test_system().await;
    let client = system.client;
    let res = client.get(ENDPOINT).send().await.unwrap();
    test_status_code!(res.status(), http::StatusCode::OK, "list jobs");
    let _ = res.json::<Vec<JobSummary>>().await.unwrap();
  }

  #[ntex::test]
  async fn wait_not_found() {
    let system = gen_default_test_system().await;
    let client = system.client;
    let wait_res = client
      .send_get(
        &format!("{ENDPOINT}/test/wait"),
        Some(&serde_json::json!({
          "condition": "yoloh"
        })),
      )
      .await;
    test_status_code!(
      wait_res.status(),
      http::StatusCode::NOT_FOUND,
      "wait job not found"
    );
  }

  #[ntex::test]
  async fn basic() {
    let system = gen_default_test_system().await;
    let client = system.client;
    let state: &str = include_str!("../../../../../examples/job_example.yml");
    let yaml: serde_yaml::Value = serde_yaml::from_str(state).unwrap();
    let job_spec = &yaml["Jobs"][0];
    let res = client
      .send_post(ENDPOINT, Some(job_spec.clone()), None::<String>)
      .await;
    test_status_code!(res.status(), http::StatusCode::CREATED, "create job");
    let job = res.json::<Job>().await.unwrap();
    let job_endpoint = format!("{ENDPOINT}/{}", &job.spec.name);
    let res = client.get(ENDPOINT).send().await.unwrap();
    let _ = res.json::<Vec<JobSummary>>().await.unwrap();
    let res = client
      .send_get(
        &format!("/processes/job/{}/wait", &job.spec.name),
        Some(&serde_json::json!({
          "condition": "yoloh"
        })),
      )
      .await;
    test_status_code!(
      res.status(),
      http::StatusCode::BAD_REQUEST,
      "wait job bad condition"
    );
    client
      .send_post(
        &format!("/processes/job/{}/start", &job.spec.name),
        None::<String>,
        None::<String>,
      )
      .await;
    let res = client
      .send_get(&format!("{job_endpoint}/inspect"), None::<String>)
      .await;
    test_status_code!(
      res.status(),
      http::StatusCode::OK,
      format!("inspect job {}", &job.spec.name)
    );
    let _ = client.send_delete(&job_endpoint, None::<String>).await;
    ntex::time::sleep(std::time::Duration::from_secs(1)).await;
    system.state.wait_event_loop().await;
  }
}
