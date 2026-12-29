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
  async fn resize_pins_the_running_job_and_defers_pending_steps() {
    use crate::{
      models::JobDb, repositories::generic::RepositoryReadByTransform,
    };
    use bollard_next::exec::{CreateExecOptions, StartExecOptions};
    use nanocl_stubs::{
      job::{JobRunState, JobStepState},
      resize::ContainerResizeResult,
    };
    use serde_json::json;
    use std::time::Duration;

    let system = gen_default_test_system().await;
    let pool = &system.state.inner.pool;
    let docker = &system.state.inner.docker_api;
    let name = format!("resize-{}", uuid::Uuid::new_v4().simple());
    let spec = json!({
      "Name": name,
      "Containers": [
        {
          "Image": "alpine:latest",
          "Cmd": ["timeout", "180", "sh", "-c",
                  "until test -f /tmp/release; do sleep 1; done"]
        },
        {"Image": "alpine:latest", "Cmd": ["true"]}
      ]
    });
    let response = system
      .client
      .send_post(ENDPOINT, Some(spec), None::<String>)
      .await;
    assert_eq!(response.status(), http::StatusCode::CREATED);
    let initial = response.json::<Job>().await.unwrap();
    let resize = async |spec: uuid::Uuid,
                        run: Option<uuid::Uuid>,
                        patches: serde_json::Value| {
      let body = json!({
        "ExpectedSpecKey": spec,
        "ExpectedRunKey": run,
        "Containers": patches
      });
      system
        .client
        .send_post(
          &format!("{ENDPOINT}/{name}/resize"),
          Some(body),
          None::<String>,
        )
        .await
    };
    let first = json!([{"PidsLimit": 64}, {}]);
    let response = resize(initial.spec_key, None, first.clone()).await;
    assert_eq!(response.status(), http::StatusCode::OK);
    let ready = response.json::<ContainerResizeResult>().await.unwrap();
    assert_eq!(ready.live_containers, 0);
    let job = JobDb::transform_read_by_pk(&name, pool).await.unwrap();
    assert_eq!(job.spec.key, ready.spec_key);
    assert_eq!(job.current_run_key, None);
    let response = system
      .client
      .send_post(
        &format!("/processes/job/{name}/start"),
        None::<String>,
        None::<String>,
      )
      .await;
    assert_eq!(response.status(), http::StatusCode::ACCEPTED);
    let run = JobDb::transform_read_by_pk(&name, pool)
      .await
      .unwrap()
      .current_run_key
      .unwrap();
    let wait = async |state: JobRunState| {
      tokio::time::timeout(Duration::from_secs(90), async {
        loop {
          let current = JobDb::inspect_run(&name, run, pool).await.unwrap();
          if current.run.state == state
            && (state.is_terminal()
              || current
                .steps
                .iter()
                .any(|s| s.state == JobStepState::Running))
          {
            break current;
          }
          assert!(!current.run.state.is_terminal(), "{current:?}");
          ntex::time::sleep(Duration::from_millis(100)).await;
        }
      })
      .await
      .unwrap()
    };
    let started = wait(JobRunState::Running).await;
    let [active, pending] = started.steps.as_slice() else {
      panic!("expected two steps")
    };
    assert_eq!(pending.state, JobStepState::Pending);
    let id = active.container_id.as_deref().unwrap();
    let pids = async |id: &str| {
      docker
        .inspect_container(id, None)
        .await
        .unwrap()
        .host_config
        .unwrap()
        .pids_limit
        .unwrap()
    };
    // A caller which inspected before start cannot accidentally resize this run.
    let change = json!([{"PidsLimit": 32}, {}]);
    let stale = resize(ready.spec_key, None, change.clone()).await;
    assert_eq!(stale.status(), http::StatusCode::CONFLICT);
    assert_eq!(pids(id).await, 64);
    let response = resize(ready.spec_key, Some(run), change).await;
    assert_eq!(response.status(), http::StatusCode::OK);
    let saved = response.json::<ContainerResizeResult>().await.unwrap();
    assert_eq!(saved.live_containers, 1);
    assert_eq!(pids(id).await, 32);
    let response =
      resize(saved.spec_key, Some(run), json!([{}, {"PidsLimit": 42}])).await;
    assert_eq!(response.status(), http::StatusCode::OK);
    let pending = response.json::<ContainerResizeResult>().await.unwrap();
    assert_eq!(pending.live_containers, 0);
    assert_eq!(JobDb::inspect_run(&name, run, pool).await.unwrap(), started);

    let release = docker
      .create_exec(
        id,
        CreateExecOptions {
          cmd: Some(vec!["touch", "/tmp/release"]),
          ..Default::default()
        },
      )
      .await
      .unwrap();
    docker
      .start_exec(
        &release.id,
        Some(StartExecOptions {
          detach: true,
          tty: false,
          output_capacity: None,
        }),
      )
      .await
      .unwrap();
    let finished = wait(JobRunState::Succeeded).await;
    assert_eq!(finished.spec, job.spec);
    let [first_step, second_step] = finished.steps.as_slice() else {
      panic!("expected two results")
    };
    assert_eq!(first_step.container_id, active.container_id);
    let second_id = second_step.container_id.as_deref().unwrap();
    assert_eq!(pids(second_id).await, 42);

    let response = resize(pending.spec_key, Some(run), first).await;
    assert_eq!(response.status(), http::StatusCode::OK);
    let next = response.json::<ContainerResizeResult>().await.unwrap();
    assert_eq!(next.live_containers, 0);
    assert_eq!(pids(id).await, 32);
    assert_eq!(
      JobDb::inspect_run(&name, run, pool).await.unwrap(),
      finished
    );
    let job = JobDb::transform_read_by_pk(&name, pool).await.unwrap();
    assert_eq!(job.current_run_key, Some(run));
    assert_eq!(job.spec_key, next.spec_key);
    crate::tasks::job::delete_for_replacement(&job, &system.state)
      .await
      .unwrap();
    system.state.wait_event_loop().await;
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
