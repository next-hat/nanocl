//! Use the real store and inventory entry points with an isolated Docker API.
//! No Docker event consumer is running for this node.
use std::sync::Mutex;

use nanocl_stubs::{
  cargo_spec::CargoSpec, system::ObjPsStatus, vm_spec::VmSpecPartial,
};
use ntex::web;
use serde_json::{Value, json};
use tokio::sync::Notify;

use super::*;
use crate::{
  models::{
    CargoAdmission, CargoObjCreateIn, DbUuid, EventDb, NodeDb,
    ObjPsStatusUpdate, OperationOwner, SystemStateInner, VmDb, VmObjCreateIn,
  },
  objects::generic::ObjCreate,
  repositories::operation,
  utils::{
    container::vm,
    tests::{TestSystem, gen_test_system},
  },
};

#[derive(Default)]
struct Docker {
  containers: BTreeMap<String, Value>,
  networks: BTreeMap<String, Value>,
  unavailable: HashSet<String>,
  omitted: HashSet<String>,
  requests: Vec<String>,
  pause: Option<(String, usize, Arc<Notify>, Arc<Notify>)>,
}

async fn inspect(request: web::HttpRequest) -> web::HttpResponse {
  let docker = request.app_value::<Arc<Mutex<Docker>>>().unwrap();
  let path = request.path();
  let id = path
    .strip_suffix("/json")
    .unwrap_or(path)
    .rsplit('/')
    .next()
    .unwrap();
  let pause = {
    let mut docker = docker.lock().unwrap();
    docker.requests.push(format!("{} {path}", request.method()));
    // Let inventory see the old outcome, then pause its guarded recheck.
    if docker.pause.as_mut().is_some_and(|(key, remaining, _, _)| {
      if key != id {
        return false;
      }
      *remaining -= 1;
      *remaining == 0
    }) {
      docker.pause.take()
    } else {
      None
    }
  };
  if let Some((_, _, reached, resume)) = pause {
    reached.notify_one();
    resume.notified().await;
  }
  let docker = docker.lock().unwrap();
  if docker.unavailable.contains(id) {
    return web::HttpResponse::InternalServerError()
      .json(&json!({"message":"unavailable"}));
  }
  if path.ends_with("/networks") {
    return web::HttpResponse::Ok()
      .json(&docker.networks.values().collect::<Vec<_>>());
  }
  if path.contains("/networks/") {
    return match docker.networks.get(id) {
      Some(network) => web::HttpResponse::Ok().json(network),
      None => web::HttpResponse::NotFound()
        .json(&json!({"message":"no such network"})),
    };
  }
  if path.ends_with("/containers/json") {
    let labels = url::form_urlencoded::parse(request.query_string().as_bytes())
      .find(|(key, _)| key == "filters")
      .map(|(_, value)| serde_json::from_str::<Value>(&value).unwrap())
      .unwrap_or_default();
    let containers = docker.containers.values().filter(|runtime| {
      !docker.omitted.contains(runtime["Id"].as_str().unwrap()) &&
      labels["label"].as_array().into_iter().flatten().all(|label| {
        let (key, value) = label.as_str().unwrap().split_once('=').unwrap();
        runtime["Config"]["Labels"][key] == value
      })
    }).map(|runtime| json!({
      "Id": runtime["Id"], "Names":[runtime["Name"]], "Labels":runtime["Config"]["Labels"]
    })).collect::<Vec<_>>();
    return web::HttpResponse::Ok().json(&containers);
  }
  match docker
    .containers
    .values()
    .find(|runtime| runtime["Id"] == id || runtime["Name"] == format!("/{id}"))
  {
    Some(runtime) => web::HttpResponse::Ok().json(runtime),
    None => web::HttpResponse::NotFound()
      .json(&json!({"message":"no such container"})),
  }
}

struct Fixture {
  system: TestSystem,
  state: SystemState,
  docker: Arc<Mutex<Docker>>,
  _server: web::test::TestServer,
}

impl Fixture {
  async fn new() -> Self {
    let system = gen_test_system(|_| {}, vars::VERSION).await;
    let docker = Arc::new(Mutex::new(Docker::default()));
    let handler = docker.clone();
    let server = web::test::server(async move |_| {
      web::App::new()
        .with_config(web::WebAppConfig::new().set_value(handler.clone()))
        .default_service(web::route().to(inspect))
    });
    let mut config = system.state.inner.config.clone();
    config.hostname = format!("inventory-{}", uuid::Uuid::new_v4().simple());
    let state = SystemState {
      inner: Arc::new(SystemStateInner {
        config,
        pool: system.state.inner.pool.clone(),
        docker_api: bollard_next::Docker::connect_with_http(
          &format!("http://{}", server.addr()),
          5,
          bollard_next::API_DEFAULT_VERSION,
        )
        .unwrap(),
        task_manager: Default::default(),
        event_emitter: system.state.inner.event_emitter.clone(),
        event_emitter_raw: Default::default(),
        pending_observations: Default::default(),
        arbiter: ntex::rt::Arbiter::current(),
      }),
    };
    let name = &state.inner.config.hostname;
    let pool = &state.inner.pool;
    NamespaceDb::create_from(NamespaceDb::new(name), pool)
      .await
      .unwrap();
    NodeDb::create_from(
      NodeDb {
        name: name.clone(),
        created_at: chrono::Utc::now(),
        endpoint: "mock-only".into(),
        version: vars::VERSION.into(),
        metadata: None,
      },
      pool,
    )
    .await
    .unwrap();
    Self {
      system,
      state,
      docker,
      _server: server,
    }
  }

  async fn status(&self, key: &str) -> ObjPsStatus {
    ObjPsStatusDb::read_by_pk(key, &self.state.inner.pool)
      .await
      .unwrap()
      .try_into()
      .unwrap()
  }

  async fn set_status(
    &self,
    key: &str,
    wanted: &str,
    actual: &str,
    prev: &str,
  ) {
    ObjPsStatusDb::update_pk(
      key,
      ObjPsStatusUpdate {
        wanted: Some(wanted.into()),
        actual: Some(actual.into()),
        prev_actual: Some(prev.into()),
        health: Some(
          if actual == "fail" {
            "unhealthy"
          } else {
            "healthy"
          }
          .into(),
        ),
        ..Default::default()
      },
      &self.state.inner.pool,
    )
    .await
    .unwrap();
  }

  async fn operation(
    &self,
    kind: &str,
    key: &str,
    incarnation: uuid::Uuid,
    spec: uuid::Uuid,
  ) -> OperationDb {
    let owner = OperationOwner {
      key: uuid::Uuid::new_v4(),
      incarnation_key: incarnation,
      resource_kind: kind.into(),
      resource_key: key.into(),
      node_name: self.state.inner.config.hostname.clone(),
      owner_boot_id: uuid::Uuid::nil().to_string(),
      lock_device: 1,
      lock_inode: 1,
    };
    let op = OperationDb::new(&owner, kind, key, spec, "start");
    let accepted = op.clone();
    run_query_owned(&self.state.inner.pool, (), move |conn| {
      transaction(conn, |conn| {
        let identity = operation::lock_incarnation(conn, incarnation)?;
        operation::accept_on_conn(conn, &identity, &accepted)?;
        operation::complete_on_conn(conn, &accepted, "completed", None)
      })
    })
    .await
    .unwrap();
    op
  }

  async fn add(
    &self,
    key: &str,
    kind: &str,
    id: &str,
    name: &str,
    labels: Value,
  ) {
    let sequence = self.docker.lock().unwrap().containers.len();
    let mut runtime = json!({
      "Id": id, "Name": format!("/{name}"), "Created": format!("2026-01-01T00:00:00.{sequence:06}Z"),
      "Config": {"Labels": labels},
      "State": {"Status":"running","Running":true,"StartedAt":"2026-01-01T00:00:01Z"}
    });
    if labels[LABEL_CONTAINER] == "app" {
      runtime["Config"]["Healthcheck"] = json!({"Test":["CMD","true"]});
      runtime["State"]["Health"] = json!({
        "Status":"healthy",
        "Log":[{"Start":"2026-01-01T01:00:00Z", "End":"2026-01-01T01:00:01Z", "ExitCode":0, "Output":"ok"}]
      });
    }
    sync_process(
      key,
      kind,
      &serde_json::from_value(runtime.clone()).unwrap(),
      &self.state,
    )
    .await
    .unwrap();
    self
      .docker
      .lock()
      .unwrap()
      .containers
      .insert(id.into(), runtime);
  }

  async fn cargo(&self) -> String {
    self.cargo_with_replicas(2).await
  }

  async fn cargo_with_replicas(&self, replicas: i32) -> String {
    let declaration: CargoSpec = serde_json::from_value(json!({
      "Name":"service", "Replicas":replicas,
      "Containers":[{"Name":"app","Image":"app"},{"Name":"logs","Image":"logs","Essential":false}],
      "InitContainers":[{"Name":"init","Image":"init"}]
    })).unwrap();
    let cargo = CargoDb::fn_create_obj(
      &CargoObjCreateIn {
        namespace: self.state.inner.config.hostname.clone(),
        version: vars::VERSION.into(),
        spec: declaration,
      },
      &self.state,
    )
    .await
    .unwrap();
    let key = cargo.spec.cargo_key;
    let pool = &self.state.inner.pool;
    let incarnation = CargoDb::incarnation(&key, pool).await.unwrap();
    let operation = self
      .operation("Cargo", &key, incarnation, cargo.spec.key)
      .await;
    self.set_status(&key, "start", "start", "starting").await;
    for ordinal in 0..replicas {
      let mut replica = NewCargoReplicaDb::new(&key, ordinal);
      replica.node_name = Some(self.state.inner.config.hostname.clone());
      let replica = CargoReplicaDb::create(replica, pool).await.unwrap();
      for (name, role, essential) in [
        ("_sandbox", CargoReplicaProcessRole::Sandbox, true),
        ("app", CargoReplicaProcessRole::App, true),
        ("init", CargoReplicaProcessRole::Init, true),
        ("logs", CargoReplicaProcessRole::App, false),
      ] {
        let id =
          format!("{}-{ordinal}-{name}", self.state.inner.config.hostname);
        self.add(&key, "cargo", &id, &format!("{id}.c"), json!({
          (LABEL_KIND): "cargo", (LABEL_CARGO_KEY): key, (LABEL_REPLICA):replica.key,
          (LABEL_REPLICA_ORDINAL):ordinal.to_string(), (LABEL_ROLE):role.as_str(),
          (LABEL_CONTAINER):name, (LABEL_ESSENTIAL):essential.to_string(),
          (cargo::LABEL_INCARNATION):incarnation, (cargo::LABEL_SPEC):cargo.spec.key,
          (cargo::LABEL_OPERATION):operation.key, "io.nanocl.n":self.state.inner.config.hostname,
        })).await;
        let mut mapping =
          NewCargoReplicaProcessDb::new(replica.key, name, role, essential);
        mapping.process_key = Some(id.clone());
        CargoReplicaProcessDb::create(mapping, pool).await.unwrap();
        if name == "init" || !essential {
          self.exit(&id);
        }
      }
    }
    key
  }

  async fn installer(&self) -> (String, String) {
    use crate::utils::container::cargo_compiler::LABEL_CARGO_NETWORK_MODE;

    let node = &self.state.inner.config.hostname;
    let key = format!("{node}.service");
    let id = format!("{node}-installer");
    self.add(&key, "cargo", &id, &format!("{key}.c"), json!({
      (LABEL_KIND): "cargo", (LABEL_CARGO_KEY): key, (LABEL_REPLICA): uuid::Uuid::new_v4(),
      (LABEL_REPLICA_ORDINAL):"0", (LABEL_ROLE):"app", (LABEL_CONTAINER):"app",
      (LABEL_ESSENTIAL):"true", (CARGO_CONTAINER_POSITION_LABEL):"0",
      (LABEL_CARGO_NETWORK_MODE): "nanoclbr0", "io.nanocl.n":node,
    })).await;
    {
      let mut docker = self.docker.lock().unwrap();
      let app = docker.containers.get_mut(&id).unwrap();
      app["Config"]["Image"] = json!("alpine:latest");
      app["HostConfig"] = json!({"NetworkMode":"nanoclbr0"});
    }
    (key, id)
  }

  async fn cargo_event(&self, key: &str, id: &str, action: &str) {
    self.try_cargo_event(key, id, action).await.unwrap();
  }

  async fn try_cargo_event(
    &self,
    key: &str,
    id: &str,
    action: &str,
  ) -> IoResult<()> {
    let event = serde_json::from_value(json!({
      "Type": "container", "Action": action,
      "Actor": {"ID": id, "Attributes": {
        "io.nanocl": "true", (LABEL_KIND): "cargo", (LABEL_CARGO_KEY): key,
        (LABEL_ROLE): "app", (LABEL_ESSENTIAL): "true", "name": format!("{id}.c")
      }}
    })).unwrap();
    crate::system::exec_docker(&event, &self.state).await
  }

  fn exit(&self, id: &str) {
    self.docker.lock().unwrap().containers.get_mut(id).unwrap()["State"] = json!({
      "Status":"exited","Running":false,"ExitCode":0,"StartedAt":"2026-01-01T00:00:01Z",
      "FinishedAt":"2026-01-01T00:00:02Z"
    });
  }

  async fn fail_recovery_event(&mut self, key: &str, app: &str) {
    let (sender, receiver) = futures::channel::mpsc::unbounded();
    drop(receiver);
    Arc::get_mut(&mut self.state.inner).unwrap().event_emitter = sender;
    let error = self.try_cargo_event(key, app, "start").await.unwrap_err();
    assert!(
      error.to_string().contains("Event emitter closed"),
      "{error}"
    );
    Arc::get_mut(&mut self.state.inner).unwrap().event_emitter =
      self.system.state.inner.event_emitter.clone();
  }

  async fn add_peer(&self) -> String {
    let node = &self.state.inner.config.hostname;
    let pool = &self.state.inner.pool;
    let mut other = NodeDb::read_by_pk(node, pool).await.unwrap();
    let name = format!("{node}-peer");
    other.name = name.clone();
    NodeDb::create_from(other, pool).await.unwrap();
    name
  }

  async fn vm(&self) -> (String, String) {
    self.create_vm(true).await
  }

  async fn create_vm(&self, with_operation: bool) -> (String, String) {
    let node = &self.state.inner.config.hostname;
    let vm = VmDb::fn_create_obj(
      &VmObjCreateIn {
        namespace: node.clone(),
        version: vars::VERSION.into(),
        spec: VmSpecPartial {
          name: "guest".into(),
          image: "/unused.img".into(),
          cloud_init: Some(false),
          ..Default::default()
        },
      },
      &self.state,
    )
    .await
    .unwrap();
    let key = vm.spec.vm_key;
    if with_operation {
      let live = VmDb::read_by_pk(&key, &self.state.inner.pool)
        .await
        .unwrap()
        .0;
      self
        .operation("Vm", &key, live.incarnation_key, vm.spec.key)
        .await;
    }
    self.set_status(&key, "start", "start", "starting").await;
    let id = format!("{node}-vm-{}", uuid::Uuid::new_v4());
    self.add(&key, "vm", &id, &format!("{key}.v"), json!({
      (LABEL_KIND):"vm", "io.nanocl.v":key,"io.nanocl.n":node,"io.nanocl.vm-spec":vm.spec.key
    })).await;
    (key, id)
  }

  async fn events(&self) -> Vec<String> {
    let filter = GenericFilter::new().r#where(
      "reporting_node",
      GenericClause::Eq(self.state.inner.config.hostname.clone()),
    );
    let mut actions = EventDb::read_by(&filter, &self.state.inner.pool)
      .await
      .unwrap()
      .into_iter()
      .map(|event| event.action)
      .collect::<Vec<_>>();
    actions.sort();
    actions
  }

  async fn inventory_updates(&self) -> usize {
    self
      .events()
      .await
      .iter()
      .filter(|action| *action == "update")
      .count()
  }

  async fn during_confirmation(
    &self,
    id: &str,
    inspection: usize,
    change: impl Future<Output = ()>,
  ) {
    self
      .during_inspection(
        id,
        inspection,
        refresh_process_observations(&self.state),
        change,
      )
      .await;
  }

  async fn during_inspection(
    &self,
    id: &str,
    inspection: usize,
    observe: impl Future<Output = IoResult<()>>,
    change: impl Future<Output = ()>,
  ) {
    self
      .during_inspections(id, inspection, observe, [change])
      .await;
  }

  async fn during_inspections(
    &self,
    id: &str,
    inspection: usize,
    observe: impl Future<Output = IoResult<()>>,
    changes: impl IntoIterator<Item = impl Future<Output = ()>>,
  ) {
    let reached = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    {
      let mut docker = self.docker.lock().unwrap();
      docker.requests.clear();
      docker.pause =
        Some((id.into(), inspection, reached.clone(), resume.clone()));
    }
    let concurrent = async {
      let mut changes = changes.into_iter().peekable();
      while let Some(change) = changes.next() {
        tokio::time::timeout(
          std::time::Duration::from_secs(30),
          reached.notified(),
        )
        .await
        .unwrap();
        change.await;
        if changes.peek().is_some() {
          self.docker.lock().unwrap().pause =
            Some((id.into(), 1, reached.clone(), resume.clone()));
        }
        resume.notify_one();
      }
    };
    let (result, ()) = futures::join!(observe, concurrent);
    result.unwrap();
  }

  async fn update_restart_count(&self, id: &str, count: u32) {
    let pool = &self.state.inner.pool;
    let row = ProcessDb::read_by_pk(id, pool).await.unwrap();
    let mut data = row.data.clone();
    data["RestartCount"] = json!(count);
    assert!(
      row
        .update_observation_if_current(row.name.clone(), data, pool)
        .await
        .unwrap()
    );
  }

  async fn cleanup(self) {
    let pool = &self.state.inner.pool;
    let name = &self.state.inner.config.hostname;
    let _ = CargoDb::clear_by_pk(&format!("{name}.service"), pool).await;
    let _ = VmDb::clear_by_pk(&format!("{name}.guest"), pool).await;
    ProcessDb::del_by(
      &GenericFilter::new()
        .r#where("node_name", GenericClause::Eq(name.clone())),
      pool,
    )
    .await
    .unwrap();
    NodeDb::del_by_pk(name, pool).await.unwrap();
    NamespaceDb::del_by_pk(name, pool).await.unwrap();
    self.system.state.wait_event_loop().await;
    let docker = self.docker.lock().unwrap();
    assert!(
      docker
        .requests
        .iter()
        .all(|request| request.starts_with("GET ")),
      "{:?}",
      docker.requests
    );
  }
}

#[test]
fn probe_timestamps_do_not_mask_material_process_changes() {
  let before = json!({
    "State": {
      "StartedAt": "run-1", "Health": {"Status":"healthy", "Log":[
        {"Start":"time-1", "End":"time-2", "ExitCode":0, "Output":"ok"}
      ]}
    },
    "NetworkSettings":{"IPAddress":"192.0.2.1"}
  });
  let mut no_probes = before.clone();
  no_probes["State"]["Health"]["Log"] = json!([]);
  assert!(!same_process_data(&no_probes, &before));
  assert!(!same_process_data(&before, &no_probes));
  let mut after = before.clone();
  after["State"]["Health"]["Log"][0]["Start"] = json!("time-3");
  after["State"]["Health"]["Log"][0]["End"] = json!("time-4");
  assert!(same_process_data(&before, &after));
  // Docker appends repeated results until the bounded probe log is full.
  let repeated = after["State"]["Health"]["Log"][0].clone();
  after["State"]["Health"]["Log"] = json!([repeated, repeated, repeated]);
  assert!(same_process_data(&before, &after));
  for field in [
    "/State/Health/Log/1/ExitCode",
    "/State/Health/Log/2/Output",
    "/State/Health/Log/0/ExitCode",
    "/State/Health/Log/0/Output",
    "/State/Health/Status",
    "/State/StartedAt",
    "/NetworkSettings/IPAddress",
  ] {
    let mut changed = after.clone();
    *changed.pointer_mut(field).unwrap() = json!("changed");
    assert!(!same_process_data(&before, &changed), "{field}");
  }
}

#[ntex::test]
async fn missed_cargo_exit_and_health_reconcile_on_boot_and_refresh() {
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let id = format!("{}-1-app", f.state.inner.config.hostname);
  let running = f.docker.lock().unwrap().containers[&id]["State"].clone();
  f.exit(&id);
  sync_processes(&f.state).await.unwrap();
  let failed = f.status(&key).await;
  assert_eq!(failed.actual, ObjPsStatusKind::Fail);
  assert_eq!(failed.health, ObjPsHealthStatusKind::Unhealthy);
  assert_eq!(failed.wanted, ObjPsStatusKind::Start);
  assert_eq!(f.events().await, ["unhealthy", "update"]);
  let mut unhealthy = running.clone();
  unhealthy["Health"]["Status"] = json!("unhealthy");
  f.docker.lock().unwrap().containers.get_mut(&id).unwrap()["State"] =
    unhealthy;
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, failed);
  f.docker.lock().unwrap().containers.get_mut(&id).unwrap()["State"] = running;
  refresh_process_observations(&f.state).await.unwrap();
  let healthy = f.status(&key).await;
  assert_eq!(healthy.actual, ObjPsStatusKind::Start);
  assert_eq!(healthy.health, ObjPsHealthStatusKind::Healthy);
  let before = ProcessDb::read_by_pk(&id, &f.state.inner.pool)
    .await
    .unwrap();
  let events = f.events().await;
  assert_eq!(
    events,
    [
      "healthy",
      "start",
      "unhealthy",
      "update",
      "update",
      "update"
    ]
  );
  let requests = f.docker.lock().unwrap().requests.len();
  {
    let mut docker = f.docker.lock().unwrap();
    let log =
      &mut docker.containers.get_mut(&id).unwrap()["State"]["Health"]["Log"];
    let mut probe = log[0].clone();
    probe["Start"] = json!("2026-01-01T02:00:00Z");
    probe["End"] = json!("2026-01-01T02:00:01Z");
    log.as_array_mut().unwrap().push(probe);
  }
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, healthy);
  assert_eq!(
    ProcessDb::read_by_pk(&id, &f.state.inner.pool)
      .await
      .unwrap()
      .updated_at,
    before.updated_at
  );
  assert_eq!(f.events().await, events);
  assert_eq!(f.docker.lock().unwrap().requests.len() - requests, 8);
  f.docker.lock().unwrap().containers.get_mut(&id).unwrap()["State"]["Health"]
    ["Status"] = json!("unhealthy");
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  // Model a completed Process write with a lost aggregate write. The next
  // scan still repairs readiness, without another Process notification.
  let mut expected = f.events().await;
  expected.push("unhealthy".into());
  expected.sort();
  f.set_status(&key, "start", "start", "starting").await;
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  assert_eq!(f.events().await, expected);
  f.cleanup().await;
}

#[ntex::test]
async fn superseded_cargo_health_events_cannot_use_cached_success() {
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let id = format!("{}-0-app", f.state.inner.config.hostname);
  let pool = &f.state.inner.pool;
  for conflicts in [1, 2] {
    f.docker.lock().unwrap().containers.get_mut(&id).unwrap()["State"]["Health"]
      ["Status"] = json!("unhealthy");
    // Keep the competing row healthy on each attempt. The first loss
    // retries the write. A second loss must force fresh readiness evidence.
    f.during_inspections(
      &id,
      1,
      f.try_cargo_event(&key, &id, "health_status: unhealthy"),
      (1..=conflicts).map(|count| f.update_restart_count(&id, count)),
    )
    .await;
    let failed = f.status(&key).await;
    assert_eq!(failed.actual, ObjPsStatusKind::Fail);
    assert_eq!(failed.health, ObjPsHealthStatusKind::Unhealthy);
    let stored = ProcessDb::read_by_pk(&id, pool).await.unwrap();
    if conflicts == 1 {
      assert_eq!(stored.data["State"]["Health"]["Status"], "unhealthy");
    } else {
      assert_eq!(stored.data["RestartCount"], 2);
      assert_eq!(stored.data["State"]["Health"]["Status"], "healthy");
    }
    f.docker.lock().unwrap().containers.get_mut(&id).unwrap()["State"]["Health"]
      ["Status"] = json!("healthy");
    refresh_process_observations(&f.state).await.unwrap();
    assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Start);
  }
  f.cleanup().await;
}

#[ntex::test]
async fn unchanged_inventory_rechecks_only_the_concurrently_changed_row() {
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let id = format!("{}-0-app", f.state.inner.config.hostname);
  let pool = &f.state.inner.pool;
  refresh_process_observations(&f.state).await.unwrap();
  let healthy = f.status(&key).await;
  for startup in [false, true] {
    let before = ProcessDb::read_by_pk(&id, pool).await.unwrap();
    let notifications = f.inventory_updates().await;
    f.during_inspection(
      &id,
      1,
      async {
        if startup {
          sync_processes(&f.state).await
        } else {
          refresh_process_observations(&f.state).await
        }
      },
      async {
        // Docker still matches the pre-scan snapshot. Change just the
        // stored data, retaining even the same timestamp.
        let mut data = before.data.clone();
        data["RestartCount"] = json!(17);
        ProcessDb::update_pk(
          &id,
          ProcessUpdateDb {
            data: Some(data),
            ..Default::default()
          },
          pool,
        )
        .await
        .unwrap();
      },
    )
    .await;
    let restored = ProcessDb::read_by_pk(&id, pool).await.unwrap();
    assert_eq!(restored.data, before.data);
    assert_eq!(f.inventory_updates().await, notifications + 1);
    assert_eq!(f.status(&key).await, healthy);
    {
      let docker = f.docker.lock().unwrap();
      for container in docker.containers.keys() {
        let path = format!("/containers/{container}/json");
        let count = docker
          .requests
          .iter()
          .filter(|req| req.ends_with(&path))
          .count();
        assert_eq!(count, if container == &id { 2 } else { 1 }, "{container}");
      }
    }
    refresh_process_observations(&f.state).await.unwrap();
    assert_eq!(f.inventory_updates().await, notifications + 1);
    assert_eq!(
      ProcessDb::read_by_pk(&id, pool).await.unwrap().updated_at,
      restored.updated_at
    );
  }
  f.cleanup().await;
}

#[ntex::test]
async fn duplicate_event_skips_siblings_but_inventory_still_finds_a_missed_exit()
 {
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let node = &f.state.inner.config.hostname;
  let app = format!("{node}-0-app");
  f.exit(&format!("{node}-1-app"));
  let before = f.status(&key).await;
  f.cargo_event(&key, &app, "start").await;
  assert_eq!(f.status(&key).await, before);
  assert!(f.state.inner.pending_observations.cargo_events().is_empty());
  {
    let requests = &f.docker.lock().unwrap().requests;
    assert_eq!(requests.len(), 1);
    assert!(requests[0].ends_with(&format!("/containers/{app}/json")));
  }
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  f.cleanup().await;
}

#[ntex::test]
async fn confirmed_cargo_restarts_are_unready_until_serving_again() {
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let node = &f.state.inner.config.hostname;
  for slot in ["app", "_sandbox"] {
    let id = format!("{node}-0-{slot}");
    let running = {
      let mut docker = f.docker.lock().unwrap();
      let state = &mut docker.containers.get_mut(&id).unwrap()["State"];
      let running = state.clone();
      // Real Docker retains Running=true between automatic attempts. The
      // previous health result cannot make the container ready in that gap.
      state["Status"] = json!("restarting");
      state["Restarting"] = json!(true);
      state["ExitCode"] = json!(31);
      running
    };
    if slot == "app" {
      f.cargo_event(&key, &id, "die").await;
    } else {
      refresh_process_observations(&f.state).await.unwrap();
    }
    let failed = f.status(&key).await;
    assert_eq!(failed.wanted, ObjPsStatusKind::Start);
    assert_eq!(failed.actual, ObjPsStatusKind::Fail, "{slot}");
    assert_eq!(failed.health, ObjPsHealthStatusKind::Unhealthy);
    refresh_process_observations(&f.state).await.unwrap();
    assert_eq!(f.status(&key).await, failed);
    f.docker.lock().unwrap().containers.get_mut(&id).unwrap()["State"] =
      running;
    refresh_process_observations(&f.state).await.unwrap();
    let recovered = f.status(&key).await;
    assert_eq!(recovered.actual, ObjPsStatusKind::Start);
    assert_eq!(recovered.health, ObjPsHealthStatusKind::Healthy);
  }
  f.cleanup().await;
}

#[ntex::test]
async fn unknown_sibling_health_cannot_mask_a_confirmed_exit() {
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let node = &f.state.inner.config.hostname;
  let first = format!("{node}-0-app");
  let last = format!("{node}-1-app");
  let set_state = |id: &str, state: Value| {
    f.docker.lock().unwrap().containers.get_mut(id).unwrap()["State"] = state;
  };
  let running = f.docker.lock().unwrap().containers[&first]["State"].clone();
  for (unknown, exited) in [(&first, &last), (&last, &first)] {
    let healthy = f.status(&key).await;
    let mut incomplete = running.clone();
    incomplete["Health"] = Value::Null;
    set_state(unknown, incomplete);
    refresh_process_observations(&f.state).await.unwrap();
    assert_eq!(f.status(&key).await, healthy);
    f.exit(exited);
    if exited == &first {
      f.cargo_event(&key, exited, "die").await;
    } else {
      refresh_process_observations(&f.state).await.unwrap();
    }
    let failed = f.status(&key).await;
    assert_eq!(failed.actual, ObjPsStatusKind::Fail);
    assert_eq!(failed.health, ObjPsHealthStatusKind::Unhealthy);
    set_state(exited, running.clone());
    refresh_process_observations(&f.state).await.unwrap();
    assert_eq!(f.status(&key).await, failed, "recovery needs both replicas");
    set_state(unknown, running.clone());
    refresh_process_observations(&f.state).await.unwrap();
    assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Start);
  }
  // An inspection error has the same asymmetry. The scan reports the
  // error, and the other replica can still prove a failure independently.
  f.docker.lock().unwrap().unavailable.insert(first);
  f.exit(&last);
  assert!(refresh_process_observations(&f.state).await.is_err());
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  f.cleanup().await;
}

#[ntex::test]
async fn a_stalled_sibling_cannot_erase_a_confirmed_exit() {
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let node = &f.state.inner.config.hostname;
  let first = format!("{node}-0-app");
  let last = format!("{node}-1-app");
  for (exited, sibling) in [(&first, &last), (&last, &first)] {
    let running = f.docker.lock().unwrap().containers[exited]["State"].clone();
    f.exit(exited);
    // The inventory read succeeds. A second inspection of the other
    // replica would stall until the deadline, in either ordinal order.
    let resume = Arc::new(Notify::new());
    f.docker.lock().unwrap().pause =
      Some((sibling.clone(), 2, Arc::new(Notify::new()), resume.clone()));
    let result = refresh_process_observations(&f.state).await;
    resume.notify_one();
    f.docker.lock().unwrap().pause = None;
    let failed = f.status(&key).await;
    assert_eq!(failed.actual, ObjPsStatusKind::Fail, "{result:?}");
    assert_eq!(failed.health, ObjPsHealthStatusKind::Unhealthy);
    result.unwrap();
    f.docker.lock().unwrap().containers.get_mut(exited).unwrap()["State"] =
      running;
    refresh_process_observations(&f.state).await.unwrap();
    assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Start);
  }
  f.cleanup().await;
}

#[ntex::test]
async fn a_stalled_sibling_cannot_hide_a_detached_local_slot() {
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let node = &f.state.inner.config.hostname;
  let missing = format!("{node}-1-app");
  let sibling = format!("{node}-0-app");
  f.docker.lock().unwrap().containers.remove(&missing);
  for exited in [false, true] {
    if exited {
      f.set_status(&key, "start", "start", "starting").await;
      f.exit(&sibling);
    }
    // A cached failure is only a hint. In either case the filtered list
    // can prove removal even if a sibling's second inspection would stall.
    let resume = Arc::new(Notify::new());
    f.docker.lock().unwrap().pause =
      Some((sibling.clone(), 2, Arc::new(Notify::new()), resume.clone()));
    let result = refresh_process_observations(&f.state).await;
    resume.notify_one();
    f.docker.lock().unwrap().pause = None;
    let failed = f.status(&key).await;
    assert_eq!(failed.actual, ObjPsStatusKind::Fail, "{result:?}");
    assert_eq!(failed.health, ObjPsHealthStatusKind::Unhealthy);
    result.unwrap();
  }
  // Conversely, an unavailable list cannot mask a confirmed exit.
  f.set_status(&key, "start", "start", "starting").await;
  f.docker
    .lock()
    .unwrap()
    .unavailable
    .insert("containers".into());
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  f.cleanup().await;
}

#[ntex::test]
async fn a_stalled_list_cannot_hide_a_confirmed_exit() {
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let node = &f.state.inner.config.hostname;
  let missing = format!("{node}-1-app");
  let sibling = format!("{node}-0-app");
  f.docker.lock().unwrap().containers.remove(&missing);
  f.exit(&sibling);
  // Keep the list pending until reconciliation returns. Only a fresh
  // inspection of the sibling can establish failure.
  let resume = Arc::new(Notify::new());
  f.docker.lock().unwrap().pause = Some((
    "containers".into(),
    1,
    Arc::new(Notify::new()),
    resume.clone(),
  ));
  let result = refresh_process_observations(&f.state).await;
  resume.notify_one();
  let failed = f.status(&key).await;
  assert_eq!(failed.actual, ObjPsStatusKind::Fail, "{result:?}");
  assert_eq!(failed.health, ObjPsHealthStatusKind::Unhealthy);
  result.unwrap();
  {
    let docker = f.docker.lock().unwrap();
    assert!(docker.pause.is_none());
    let path = format!("/containers/{sibling}/json");
    assert_eq!(
      docker
        .requests
        .iter()
        .filter(|r| r.ends_with(&path))
        .count(),
      2
    );
  }

  // Reverse the ordering. Let the original list return only after the
  // second inspection starts, and keep that inspection blocked.
  f.set_status(&key, "start", "start", "starting").await;
  let resume = Arc::new(Notify::new());
  f.during_confirmation("containers", 1, async {
    let inspecting = Arc::new(Notify::new());
    f.docker.lock().unwrap().pause =
      Some((sibling.clone(), 1, inspecting.clone(), resume.clone()));
    tokio::time::timeout(
      std::time::Duration::from_secs(10),
      inspecting.notified(),
    )
    .await
    .unwrap();
  })
  .await;
  resume.notify_one();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  f.cleanup().await;
}

#[ntex::test]
async fn an_inspection_error_does_not_hide_a_verified_removal() {
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let node = &f.state.inner.config.hostname;
  let missing = format!("{node}-0-app");
  {
    let mut docker = f.docker.lock().unwrap();
    docker.containers.remove(&missing);
    docker.unavailable.insert(format!("{node}-1-app"));
  }
  // A 404 during the guarded recheck can precede Process detachment.
  let result = cargo::reduce_runtime_readiness(
    &key,
    crate::models::CargoReadinessTrigger::Scan,
    "inventory",
    &f.state,
    cargo::lifecycle_lock(&key).observe_owned().await,
  )
  .await
  .unwrap();
  assert_eq!(result, Some(false));
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);

  // The regular scan detaches the row. A truncated list still cannot
  // prove absence, and the sibling's inspection error remains visible.
  f.set_status(&key, "start", "start", "starting").await;
  let healthy = f.status(&key).await;
  for omitted in ["0-_sandbox", "1-app"] {
    f.docker
      .lock()
      .unwrap()
      .omitted
      .insert(format!("{node}-{omitted}"));
    assert!(refresh_process_observations(&f.state).await.is_err());
    assert_eq!(f.status(&key).await, healthy, "omitted {omitted}");
    f.docker.lock().unwrap().omitted.clear();
  }
  assert!(refresh_process_observations(&f.state).await.is_err());
  let failed = f.status(&key).await;
  assert_eq!(failed.actual, ObjPsStatusKind::Fail);
  assert_eq!(failed.health, ObjPsHealthStatusKind::Unhealthy);
  f.cleanup().await;
}

#[ntex::test]
async fn secret_mutations_notify_inventory_without_live_secret_events() {
  use nanocl_stubs::secret::{SecretPartial, SecretUpdate};

  use crate::{
    models::SecretDb,
    objects::generic::{ObjDelByPk, ObjPatchByPk},
  };

  let f = Fixture::new().await;
  let name = &f.state.inner.config.hostname;
  let check = async |expected| {
    for _ in 0..2 {
      refresh_process_observations(&f.state).await.unwrap();
      assert_eq!(f.inventory_updates().await, expected);
    }
  };
  // Call the storage hooks directly, omitting the live Secret events.
  let secret = SecretPartial {
    name: name.clone(),
    kind: "nanocl.io/tls".into(),
    immutable: false,
    data: json!({"Certificate": "initial", "CertificateKey": "key"}),
    metadata: None,
  };
  SecretDb::fn_create_obj(&secret, &f.state).await.unwrap();
  check(1).await;
  for cert in ["rotated", "replacement"] {
    let update = SecretUpdate {
      data: json!({"Certificate": cert, "CertificateKey": "key"}),
      metadata: None,
    };
    SecretDb::fn_patch_obj_by_pk(name, &update, &f.state)
      .await
      .unwrap();
  }
  check(2).await;
  SecretDb::fn_del_obj_by_pk(name, &(), &f.state)
    .await
    .unwrap();
  check(3).await;
  f.cleanup().await;
}

#[ntex::test]
async fn stale_job_cleanup_notifies_only_for_rows_it_removes() {
  let f = Fixture::new().await;
  let id = format!("{}-job", f.state.inner.config.hostname);
  for concurrent_delete in [true, false] {
    f.add(&id, "job", &id, &id, json!({})).await;
    f.docker.lock().unwrap().containers.clear();
    if concurrent_delete {
      // The row was present at the start of the scan, but a destroy
      // handler removed it while Docker was returning the container list.
      f.during_inspection("containers", 1, sync_processes(&f.state), async {
        ProcessDb::del_by_pk(&id, &f.state.inner.pool)
          .await
          .unwrap();
      })
      .await;
      assert!(f.events().await.is_empty());
    } else {
      sync_processes(&f.state).await.unwrap();
      sync_processes(&f.state).await.unwrap();
      assert_eq!(f.events().await, ["update"]);
    }
    assert!(local_processes(&f.state).await.unwrap().is_empty());
  }
  f.cleanup().await;
}

async fn check_network_removal(event: bool) {
  use crate::utils::container::network::{reconcile_networks, refresh_network};
  let f = Fixture::new().await;
  let name = "private-api";
  let destroy = serde_json::from_value(json!({
    "Type":"network", "Action":"destroy",
    "Actor":{"ID":"old-id","Attributes":{"name":name}}
  }))
  .unwrap();
  f.docker.lock().unwrap().networks.insert(
    name.into(),
    json!({"Name":name, "Id":"replacement",
      "IPAM":{"Config":[{"Gateway":"192.0.2.1"}]}}),
  );
  refresh_network(name, Some(name), &f.state).await.unwrap();
  refresh_process_observations(&f.state).await.unwrap();
  let before = f.inventory_updates().await;
  // A stale event must keep the same-name replacement and stay silent.
  crate::system::exec_docker(&destroy, &f.state)
    .await
    .unwrap();
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.inventory_updates().await, before);
  f.docker.lock().unwrap().networks.clear();
  for _ in 0..2 {
    if event {
      crate::system::exec_docker(&destroy, &f.state)
        .await
        .unwrap();
    } else {
      reconcile_networks(&f.state).await.unwrap();
    }
    refresh_process_observations(&f.state).await.unwrap();
    assert_eq!(f.inventory_updates().await, before + 1);
  }
  f.cleanup().await;
}

#[ntex::test]
async fn network_destroy_notifies_controllers_once() {
  check_network_removal(true).await;
}

#[ntex::test]
async fn network_pruning_notifies_controllers_once() {
  check_network_removal(false).await;
}

#[ntex::test]
async fn gateway_changes_notify_controllers_without_process_changes() {
  use crate::utils::container::network::refresh_network;
  let f = Fixture::new().await;
  let name = "private-api";
  let inspect = || refresh_network(name, Some(name), &f.state);
  f.docker.lock().unwrap().networks.insert(
    name.into(),
    json!({
      "Name":name, "Id":"network", "IPAM":{"Config":[{"Subnet":"192.0.2.0/24"}]}
    }),
  );
  inspect().await.unwrap();
  refresh_process_observations(&f.state).await.unwrap();
  let before = f.inventory_updates().await;
  for (index, gateway) in ["192.0.2.1", "192.0.2.2"].iter().enumerate() {
    f.docker.lock().unwrap().networks.get_mut(name).unwrap()["IPAM"]["Config"]
      [0]["Gateway"] = json!(gateway);
    inspect().await.unwrap();
    inspect().await.unwrap();
    refresh_process_observations(&f.state).await.unwrap();
    assert_eq!(f.inventory_updates().await, before + index + 1);
    inspect().await.unwrap();
    refresh_process_observations(&f.state).await.unwrap();
    assert_eq!(f.inventory_updates().await, before + index + 1);
  }
  f.cleanup().await;
}

#[ntex::test]
async fn event_address_changes_notify_on_the_next_unchanged_scan() {
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let id = format!("{}-0-app", f.state.inner.config.hostname);
  let pool = &f.state.inner.pool;
  refresh_process_observations(&f.state).await.unwrap();
  let healthy = f.status(&key).await;
  let before = f.inventory_updates().await;
  for address in ["192.0.2.2", "192.0.2.3"] {
    f.docker.lock().unwrap().containers.get_mut(&id).unwrap()["NetworkSettings"] =
      json!({"Networks":{"private":{"IPAddress":address}}});
    // A queued exec event can observe a new address before inventory does.
    f.cargo_event(&key, &id, "exec_die").await;
    let row = ProcessDb::read_by_pk(&id, pool).await.unwrap();
    assert_eq!(
      row.data["NetworkSettings"]["Networks"]["private"]["IPAddress"],
      address
    );
  }
  let changed = ProcessDb::read_by_pk(&id, pool).await.unwrap();
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.inventory_updates().await, before + 1);
  // A repeated probe seen first through an event must not schedule another
  // refresh or change the row timestamp.
  {
    let mut docker = f.docker.lock().unwrap();
    let log =
      &mut docker.containers.get_mut(&id).unwrap()["State"]["Health"]["Log"];
    let mut probe = log[0].clone();
    probe["Start"] = json!("2026-01-01T04:00:00Z");
    log.as_array_mut().unwrap().push(probe);
  }
  f.cargo_event(&key, &id, "exec_die").await;
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.inventory_updates().await, before + 1);
  assert_eq!(
    ProcessDb::read_by_pk(&id, pool).await.unwrap().updated_at,
    changed.updated_at
  );
  assert_eq!(f.status(&key).await, healthy);
  f.cleanup().await;
}

#[ntex::test]
async fn readiness_includes_required_slots_beyond_the_first_process_page() {
  let f = Fixture::new().await;
  // Four containers per replica put the oldest replica outside the default
  // page of 100. The complete serving set is required in both directions.
  let key = f.cargo_with_replicas(26).await;
  let app = format!("{}-0-app", f.state.inner.config.hostname);
  let running = f.docker.lock().unwrap().containers[&app]["State"].clone();
  f.exit(&app);
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  f.docker.lock().unwrap().containers.get_mut(&app).unwrap()["State"] = running;
  f.cargo_event(&key, &app, "start").await;
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Start);
  f.cleanup().await;
}

#[ntex::test]
async fn busy_bootstrap_leaves_mutation_admission_available() {
  use futures::FutureExt;
  let f = Fixture::new().await;
  let (key, id) = f.installer().await;
  let instance = f.docker.lock().unwrap().containers[&id].clone();
  let observed = [CargoBootstrapProcess::from_inspect(
    &serde_json::from_value(instance).unwrap(),
  )
  .unwrap()];
  let lock = cargo::lifecycle_lock(&key);
  let observer = lock.clone().try_observe_owned().unwrap();
  {
    let bootstrap = sync_bootstrap_cargo(&key, &observed, &f.state);
    futures::pin_mut!(bootstrap);
    let attempt = bootstrap.as_mut().now_or_never();
    let request = lock.clone().admit_owned(&CargoAdmission::Required);
    futures::pin_mut!(request);
    assert!(
      request.as_mut().now_or_never().is_none(),
      "a user mutation should wait for observation, not conflict with bootstrap"
    );
    drop(observer);
    let mutation = request.await.unwrap();
    assert_eq!(
      attempt.unwrap().unwrap_err().inner.kind(),
      std::io::ErrorKind::WouldBlock
    );
    drop(mutation);
  }
  f.cleanup().await;
}

#[ntex::test]
async fn busy_installer_retries_with_fresh_inventory_without_delaying_vm_stop()
{
  let f = Fixture::new().await;
  let (key, id) = f.installer().await;
  let (vm, vmid) = f.vm().await;
  f.set_status(&vm, "stop", "stopping", "start").await;
  f.exit(&vmid);
  let guard = cargo::lifecycle_lock(&key).try_lock_owned().unwrap();
  let result = tokio::time::timeout(
    std::time::Duration::from_secs(30),
    sync_processes(&f.state),
  )
  .await
  .expect("startup must finish while a user operation owns the Cargo");
  assert_eq!(
    result.unwrap_err().inner.kind(),
    std::io::ErrorKind::WouldBlock
  );
  assert_eq!(f.status(&vm).await.actual, ObjPsStatusKind::Stop);
  assert!(refresh_process_observations(&f.state).await.is_err());
  let pool = &f.state.inner.pool;
  assert!(CargoDb::read_by_pk(&key, pool).await.is_err());
  drop(guard);

  // The queued startup work must survive a failed inspection. Rebuild the
  // installer from live evidence when Docker is available again.
  f.docker.lock().unwrap().unavailable.insert(id.clone());
  assert!(refresh_process_observations(&f.state).await.is_err());
  assert!(CargoDb::read_by_pk(&key, pool).await.is_err());
  {
    let mut docker = f.docker.lock().unwrap();
    docker.unavailable.clear();
    docker.omitted.insert(id.clone());
  }
  assert!(refresh_process_observations(&f.state).await.is_err());
  assert!(CargoDb::read_by_pk(&key, pool).await.is_err());
  {
    let mut docker = f.docker.lock().unwrap();
    docker.omitted.clear();
    docker.containers.get_mut(&id).unwrap()["State"]["Health"]["Status"] =
      json!("unhealthy");
  }
  refresh_process_observations(&f.state).await.unwrap();
  let failed = f.status(&key).await;
  assert_eq!(failed.actual, ObjPsStatusKind::Fail);
  assert_eq!(failed.health, ObjPsHealthStatusKind::Unhealthy);
  let slots = CargoReplicaDb::runtime_slots(&key, pool).await.unwrap();
  assert_eq!(slots.len(), 1);
  assert_eq!(slots[0].1.process_key.as_ref(), Some(&id));
  // Once adopted, even a busy lock must not schedule another bootstrap.
  let _guard = cargo::lifecycle_lock(&key).try_lock_owned().unwrap();
  f.docker.lock().unwrap().requests.clear();
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, failed);
  assert!(
    !f.docker
      .lock()
      .unwrap()
      .requests
      .iter()
      .any(|r| r.ends_with("/containers/json"))
  );
  f.cleanup().await;
}

#[ntex::test]
async fn deferred_bootstrap_rechecks_a_missing_process_before_adoption() {
  let f = Fixture::new().await;
  let (key, id) = f.installer().await;
  let pool = &f.state.inner.pool;
  let pending = &f.state.inner.pending_observations;
  let guard = cargo::lifecycle_lock(&key).try_observe_owned().unwrap();
  assert_eq!(
    sync_processes(&f.state).await.unwrap_err().inner.kind(),
    std::io::ErrorKind::WouldBlock
  );
  drop(guard);
  ProcessDb::del_by_pk(&id, pool).await.unwrap();
  f.docker.lock().unwrap().unavailable.insert(id.clone());
  assert!(refresh_process_observations(&f.state).await.is_err());
  assert!(pending.bootstraps()[&key].contains(&id));
  assert!(ProcessDb::read_by_pk(&id, pool).await.is_err());

  // Recover the missing observation without adopting an incomplete scan.
  f.docker.lock().unwrap().unavailable.clear();
  assert!(refresh_process_observations(&f.state).await.is_err());
  assert!(ProcessDb::read_by_pk(&id, pool).await.is_ok());
  assert!(CargoDb::read_by_pk(&key, pool).await.is_err());
  assert!(pending.bootstraps()[&key].contains(&id));
  refresh_process_observations(&f.state).await.unwrap();
  assert!(!pending.bootstraps().contains_key(&key));
  let slots = CargoReplicaDb::runtime_slots(&key, pool).await.unwrap();
  assert_eq!(slots.len(), 1);
  assert_eq!(slots[0].1.process_key.as_ref(), Some(&id));
  f.cleanup().await;
}

#[ntex::test]
async fn deferred_bootstrap_does_not_adopt_a_different_generation() {
  let f = Fixture::new().await;
  let (key, id) = f.installer().await;
  let guard = cargo::lifecycle_lock(&key).try_observe_owned().unwrap();
  assert_eq!(
    sync_processes(&f.state).await.unwrap_err().inner.kind(),
    std::io::ErrorKind::WouldBlock
  );
  drop(guard);

  // The old ID still inspects successfully but the next list also
  // contains a new runtime with the same Cargo key.
  let other = format!("{id}-other");
  {
    let mut docker = f.docker.lock().unwrap();
    let mut new = docker.containers[&id].clone();
    new["Id"] = json!(other);
    new["Name"] = json!(format!("/{key}-other.c"));
    new["Config"]["Labels"][cargo::LABEL_OPERATION] =
      json!(uuid::Uuid::new_v4());
    docker.containers.insert(other.clone(), new);
  }
  refresh_process_observations(&f.state).await.unwrap();
  f.docker.lock().unwrap().containers.remove(&other);
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(
    CargoDb::read_by_pk(&key, &f.state.inner.pool)
      .await
      .unwrap_err()
      .inner
      .kind(),
    std::io::ErrorKind::NotFound
  );
  f.cleanup().await;
}

#[ntex::test]
async fn completed_operation_retires_deferred_installer_adoption() {
  let f = Fixture::new().await;
  let (key, id) = f.installer().await;
  let pool = &f.state.inner.pool;
  sync_processes(&f.state).await.unwrap();
  let (live, spec, _) = CargoDb::read_by_pk(&key, pool).await.unwrap();
  let pending = &f.state.inner.pending_observations;

  // Startup can rediscover the installer, but cannot reattach it while
  // a lifecycle request holds the lock.
  ProcessDb::del_by_pk(&id, pool).await.unwrap();
  let guard = cargo::lifecycle_lock(&key).try_lock_owned().unwrap();
  assert_eq!(
    sync_processes(&f.state).await.unwrap_err().inner.kind(),
    std::io::ErrorKind::WouldBlock
  );
  assert!(pending.bootstraps()[&key].contains(&id));
  f.operation("Cargo", &key, live.incarnation_key, spec.key)
    .await;
  drop(guard);

  // The operation has finished, but its decision still owns the slot.
  refresh_process_observations(&f.state).await.unwrap();
  assert!(!pending.bootstraps().contains_key(&key));
  sync_processes(&f.state).await.unwrap();
  assert!(!pending.bootstraps().contains_key(&key));
  let slots = CargoReplicaDb::runtime_slots(&key, pool).await.unwrap();
  assert_eq!(slots.len(), 1);
  assert!(slots[0].1.process_key.is_none());
  assert_eq!(
    CargoDb::read_by_pk(&key, pool).await.unwrap().1.key,
    spec.key
  );
  f.cleanup().await;
}

#[ntex::test]
async fn installer_bootstrap_preserves_observed_health_on_repeated_startup() {
  let f = Fixture::new().await;
  let (key, id) = f.installer().await;
  f.docker.lock().unwrap().containers.get_mut(&id).unwrap()["State"]["Health"]
    ["Status"] = json!("unhealthy");
  sync_processes(&f.state).await.unwrap();
  let failed = f.status(&key).await;
  assert_eq!(failed.actual, ObjPsStatusKind::Fail);
  assert_eq!(failed.health, ObjPsHealthStatusKind::Unhealthy);
  let events = f.events().await;
  let pool = &f.state.inner.pool;
  let mappings = CargoReplicaDb::runtime_slots(&key, pool).await.unwrap();
  assert_eq!(mappings.len(), 1);
  sync_processes(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, failed);
  assert_eq!(f.events().await, events);
  assert_eq!(
    CargoReplicaDb::runtime_slots(&key, pool).await.unwrap(),
    mappings
  );
  f.set_status(&key, "stop", "stop", "stopping").await;
  let stopped = f.status(&key).await;
  sync_processes(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, stopped);
  assert!(
    !f.state
      .inner
      .pending_observations
      .bootstraps()
      .contains_key(&key)
  );
  f.cleanup().await;
}

#[ntex::test]
async fn installer_replacement_reattaches_only_after_confirmed_removal() {
  let f = Fixture::new().await;
  let (key, old) = f.installer().await;
  let pool = &f.state.inner.pool;
  sync_processes(&f.state).await.unwrap();
  let slots = CargoReplicaDb::runtime_slots(&key, pool).await.unwrap();
  let healthy = f.status(&key).await;
  assert_eq!(healthy.actual, ObjPsStatusKind::Start);
  let replacement = format!("{old}-new");
  {
    let mut docker = f.docker.lock().unwrap();
    let mut app = docker.containers.remove(&old).unwrap();
    app["Id"] = json!(replacement);
    app["State"]["Health"]["Status"] = json!("unhealthy");
    docker.containers.insert(replacement.clone(), app);
    docker.unavailable.insert(old.clone());
  }
  // An unlisted ID with a failed inspection still owns its attachment.
  assert!(sync_processes(&f.state).await.is_err());
  assert_eq!(
    CargoReplicaDb::runtime_slots(&key, pool).await.unwrap(),
    slots
  );
  assert_eq!(f.status(&key).await, healthy);

  // The same scan that proves the old ID absent can attach a replacement
  // with the exact installer identity and reduce its actual health.
  f.docker.lock().unwrap().unavailable.clear();
  sync_processes(&f.state).await.unwrap();
  let current = CargoReplicaDb::runtime_slots(&key, pool).await.unwrap();
  assert_eq!(current.len(), 1);
  assert_eq!(current[0].0, slots[0].0);
  assert_eq!(current[0].1.key, slots[0].1.key);
  assert_eq!(current[0].1.process_key.as_ref(), Some(&replacement));
  let failed = f.status(&key).await;
  assert_eq!(failed.actual, ObjPsStatusKind::Fail);
  assert_eq!(failed.health, ObjPsHealthStatusKind::Unhealthy);

  // A matching Docker name must never replace a durable replica UUID.
  {
    let mut docker = f.docker.lock().unwrap();
    let mut other = docker.containers.remove(&replacement).unwrap();
    let id = format!("{old}-foreign");
    other["Id"] = json!(id);
    other["Config"]["Labels"][LABEL_REPLICA] = json!(uuid::Uuid::new_v4());
    other["State"]["Health"]["Status"] = json!("healthy");
    docker.containers.insert(id, other);
  }
  let error = sync_processes(&f.state).await.unwrap_err();
  assert!(
    error
      .to_string()
      .contains("conflicts with persisted replica identity"),
    "{error}"
  );
  let detached = CargoReplicaDb::runtime_slots(&key, pool).await.unwrap();
  assert_eq!(detached[0].0, slots[0].0);
  assert!(detached[0].1.process_key.is_none());
  assert_eq!(f.status(&key).await, failed);
  f.cleanup().await;
}

#[ntex::test]
async fn vm_auxiliary_error_keeps_a_canonical_stop_for_guarded_confirmation() {
  let f = Fixture::new().await;
  let (key, id) = f.vm().await;
  let node = &f.state.inner.config.hostname;
  let aux = format!("{node}-init");
  f.add(
    &key,
    "vm",
    &aux,
    &format!("{key}.init.v"),
    json!({
      (LABEL_KIND):"vm", "io.nanocl.v":key, "io.nanocl.n":node,
      "io.nanocl.init-v":"true"
    }),
  )
  .await;
  f.set_status(&key, "stop", "stopping", "start").await;
  let stopping = f.status(&key).await;
  f.exit(&id);
  f.exit(&aux);
  f.docker.lock().unwrap().unavailable.insert(aux.clone());

  // Force both inspection orders. On the second pass the auxiliary is
  // reachable again in time for the guarded check, without a new event.
  for (order, recovered) in [([&aux, &id], false), ([&id, &aux], true)] {
    let mut inventory = RuntimeInventory::default();
    for process_id in order {
      let row = ProcessDb::read_by_pk(process_id, &f.state.inner.pool)
        .await
        .unwrap();
      inventory.refresh(row, &f.state).await;
    }
    assert_eq!(inventory.vm_running.get(&key), Some(&Some(false)));
    if recovered {
      f.docker.lock().unwrap().unavailable.clear();
    }
    // The failed observation remains reportable even if confirmation succeeds.
    assert!(inventory.finish(&f.state).await.is_err());
    if !recovered {
      assert_eq!(f.status(&key).await, stopping);
    }
  }
  let stopped = f.status(&key).await;
  assert_eq!(stopped.wanted, ObjPsStatusKind::Stop);
  assert_eq!(stopped.actual, ObjPsStatusKind::Stop);
  let events = f.events().await;
  assert_eq!(events.iter().filter(|action| *action == "stop").count(), 1);
  f.cleanup().await;
}

#[ntex::test]
async fn vm_absence_survives_failed_cleanup_but_rejects_a_new_attachment() {
  let f = Fixture::new().await;
  let (key, id) = f.vm().await;
  f.set_status(&key, "stop", "stopping", "start").await;
  let stopping = f.status(&key).await;
  let pool = &f.state.inner.pool;
  let row = ProcessDb::read_by_pk(&id, pool).await.unwrap();
  f.docker.lock().unwrap().containers.remove(&id);

  // The scan deletes the old row. A new attachment appears after the
  // guarded Process snapshot. Its immutable ID has not been checked.
  f.during_confirmation(&format!("{key}.v"), 1, async {
    ProcessDb::create_from(row.clone(), pool).await.unwrap();
  })
  .await;
  assert_eq!(f.status(&key).await, stopping);

  // Simulate the delete returning a storage error after a real 404. The
  // status transaction may accept only the row independently checked again.
  let mut inventory = RuntimeInventory::default();
  assert!(
    inspect_process(&id, "vm", &key, Some(&row), &f.state)
      .await
      .unwrap()
      .is_none()
  );
  assert!(!inventory.record_removal(
    &id,
    Err(IoError::interrupted("Process", "delete failed"))
  ));
  assert_eq!(
    inventory.finish(&f.state).await.unwrap_err().context(),
    Some("Process")
  );
  assert!(ProcessDb::read_by_pk(&id, pool).await.is_ok());
  let stopped = f.status(&key).await;
  assert_eq!(stopped.wanted, ObjPsStatusKind::Stop);
  assert_eq!(stopped.actual, ObjPsStatusKind::Stop);
  refresh_process_observations(&f.state).await.unwrap();
  assert!(ProcessDb::read_by_pk(&id, pool).await.is_err());
  assert_eq!(f.status(&key).await, stopped);
  assert_eq!(
    f.events()
      .await
      .iter()
      .filter(|action| *action == "stop")
      .count(),
    1
  );
  f.cleanup().await;
}

#[ntex::test]
async fn interrupted_ordinary_vm_stop_is_settled_only_on_confirmation() {
  let f = Fixture::new().await;
  let (key, id) = f.vm().await;
  f.set_status(&key, "stop", "stopping", "start").await;
  let stopping = f.status(&key).await;
  f.exit(&id);
  f.docker.lock().unwrap().containers.get_mut(&id).unwrap()["State"]["Running"] =
    Value::Null;
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, stopping);
  f.docker.lock().unwrap().containers.get_mut(&id).unwrap()["State"] =
    json!({"Status":"restarting","Running":true,"Restarting":true});
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, stopping);
  for status in ["running", "restarting", "stopping", "removing"] {
    f.exit(&id);
    f.docker.lock().unwrap().containers.get_mut(&id).unwrap()["State"]["Status"] =
      json!(status);
    refresh_process_observations(&f.state).await.unwrap();
    assert_eq!(f.status(&key).await, stopping, "{status}");
  }
  f.exit(&id);
  f.docker.lock().unwrap().omitted.insert(id.clone());
  assert!(refresh_process_observations(&f.state).await.is_err());
  assert_eq!(f.status(&key).await, stopping);
  f.docker.lock().unwrap().omitted.clear();
  let lifecycle = vm::lifecycle_lock(&key).lock_owned().await;
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, stopping);
  drop(lifecycle);
  sync_processes(&f.state).await.unwrap();
  let stopped = f.status(&key).await;
  assert_eq!(stopped.wanted, ObjPsStatusKind::Stop);
  assert_eq!(stopped.actual, ObjPsStatusKind::Stop);
  assert_eq!(stopped.prev_actual, ObjPsStatusKind::Stopping);
  let events = f.events().await;
  assert_eq!(events.iter().filter(|action| *action == "stop").count(), 1);
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, stopped);
  assert_eq!(f.events().await, events);
  f.cleanup().await;
}

#[ntex::test]
async fn legacy_vm_needs_local_evidence_when_placement_is_ambiguous() {
  let f = Fixture::new().await;
  let (key, id) = f.create_vm(false).await;
  let peer = f.add_peer().await;
  let pool = &f.state.inner.pool;
  assert!(
    OperationDb::current("Vm", &key, pool)
      .await
      .unwrap()
      .is_none()
  );
  let running = f.status(&key).await;
  f.exit(&id);
  let exited = f.docker.lock().unwrap().containers.remove(&id).unwrap();
  let owner = peer.clone();
  let remote = id.clone();
  run_query_owned(pool, (), move |conn| {
    diesel::update(processes::table.find(remote))
      .set(processes::node_name.eq(owner))
      .execute(conn)
      .map_err(ProcessDb::map_err)?;
    Ok(())
  })
  .await
  .unwrap();
  // Neither a foreign row nor the absence of that row proves a local exit.
  refresh_process_observations(&f.state).await.unwrap();
  ProcessDb::del_by_pk(&id, pool).await.unwrap();
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, running);
  assert!(f.events().await.is_empty());
  assert!(f.docker.lock().unwrap().requests.is_empty());
  sync_processes(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, running);

  // A local runtime with the retained boot revision is positive evidence.
  f.docker.lock().unwrap().containers.insert(id, exited);
  sync_processes(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  NodeDb::del_by_pk(&peer, pool).await.unwrap();
  f.cleanup().await;
}

#[ntex::test]
async fn a_stopped_cargo_with_start_intent_still_checks_a_detached_app() {
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let id = format!("{}-0-app", f.state.inner.config.hostname);
  f.set_status(&key, "start", "stop", "starting").await;
  let before = f.status(&key).await;

  // A detached slot alone cannot prove the application is gone.
  ProcessDb::del_by_pk(&id, &f.state.inner.pool)
    .await
    .unwrap();
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, before);
  f.docker.lock().unwrap().containers.remove(&id);
  refresh_process_observations(&f.state).await.unwrap();
  let failed = f.status(&key).await;
  assert_eq!(failed.wanted, ObjPsStatusKind::Start);
  assert_eq!(failed.actual, ObjPsStatusKind::Fail);
  assert_eq!(failed.health, ObjPsHealthStatusKind::Unhealthy);
  let events = f.events().await;
  assert_eq!(
    events
      .iter()
      .filter(|action| *action == "unhealthy")
      .count(),
    1
  );
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, failed);
  assert_eq!(f.events().await, events);

  f.set_status(&key, "stop", "stop", "stopping").await;
  let stopped = f.status(&key).await;
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, stopped);
  assert_eq!(f.events().await, events);
  f.cleanup().await;
}

#[ntex::test]
async fn incomplete_inventory_and_detached_cargo_slots_require_proof() {
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let id = format!("{}-0-app", f.state.inner.config.hostname);
  let pool = &f.state.inner.pool;
  let healthy = f.status(&key).await;

  f.docker.lock().unwrap().omitted.insert(id.clone());
  sync_processes(&f.state).await.unwrap();
  assert!(ProcessDb::read_by_pk(&id, pool).await.is_ok());
  assert_eq!(f.status(&key).await, healthy);

  // The Process FK is SET NULL. A missing row is not a missing container.
  f.docker.lock().unwrap().omitted.clear();
  ProcessDb::del_by_pk(&id, pool).await.unwrap();
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, healthy);
  {
    let mut docker = f.docker.lock().unwrap();
    docker.containers.remove(&id);
    docker.unavailable.insert("containers".into());
  }
  assert!(refresh_process_observations(&f.state).await.is_err());
  assert_eq!(f.status(&key).await, healthy);
  f.docker.lock().unwrap().unavailable.clear();
  // A filtered list that omits an inspected sibling cannot prove removal.
  let sibling = format!("{}-1-app", f.state.inner.config.hostname);
  f.docker.lock().unwrap().omitted.insert(sibling);
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, healthy);
  f.docker.lock().unwrap().omitted.clear();
  refresh_process_observations(&f.state).await.unwrap();
  let failed = f.status(&key).await;
  assert_eq!(failed.actual, ObjPsStatusKind::Fail);
  assert_eq!(failed.health, ObjPsHealthStatusKind::Unhealthy);
  let events = f.events().await;
  sync_processes(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, failed);
  assert_eq!(f.events().await, events);
  f.cleanup().await;
}

#[ntex::test]
async fn failed_inventory_notification_retries_once_without_another_write() {
  let mut f = Fixture::new().await;
  f.cargo().await;
  let id = format!("{}-0-init", f.state.inner.config.hostname);
  let (sender, receiver) = futures::channel::mpsc::unbounded();
  drop(receiver);
  Arc::get_mut(&mut f.state.inner).unwrap().event_emitter = sender;
  let error = sync_processes(&f.state).await.unwrap_err();
  assert!(
    error.to_string().contains("Event emitter closed"),
    "{error}"
  );
  let row = ProcessDb::read_by_pk(&id, &f.state.inner.pool)
    .await
    .unwrap();
  assert_eq!(row.data["State"]["Status"], "exited");
  assert!(f.events().await.is_empty());

  Arc::get_mut(&mut f.state.inner).unwrap().event_emitter =
    f.system.state.inner.event_emitter.clone();
  refresh_process_observations(&f.state).await.unwrap();
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.events().await, ["update"]);
  assert_eq!(
    ProcessDb::read_by_pk(&id, &f.state.inner.pool)
      .await
      .unwrap()
      .updated_at,
    row.updated_at
  );
  f.cleanup().await;
}

#[ntex::test]
async fn unavailable_event_loop_rolls_back_aggregate_changes_until_retry() {
  let mut f = Fixture::new().await;
  let cargo = f.cargo().await;
  let (vm, id) = f.vm().await;
  f.exit(&format!("{}-0-app", f.state.inner.config.hostname));
  f.exit(&id);
  let healthy = f.status(&cargo).await;
  let running = f.status(&vm).await;
  let (sender, receiver) = futures::channel::mpsc::unbounded();
  drop(receiver);
  Arc::get_mut(&mut f.state.inner).unwrap().event_emitter = sender;
  let error = refresh_process_observations(&f.state).await.unwrap_err();
  assert!(
    error.to_string().contains("Event emitter closed"),
    "{error}"
  );
  assert_eq!(f.status(&cargo).await, healthy);
  assert_eq!(f.status(&vm).await, running);
  assert!(f.events().await.is_empty());

  Arc::get_mut(&mut f.state.inner).unwrap().event_emitter =
    f.system.state.inner.event_emitter.clone();
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&cargo).await.actual, ObjPsStatusKind::Fail);
  assert_eq!(f.status(&vm).await.actual, ObjPsStatusKind::Fail);
  assert_eq!(f.events().await, ["die", "unhealthy", "update"]);
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.events().await, ["die", "unhealthy", "update"]);
  f.cleanup().await;
}

#[ntex::test]
async fn completed_coordinator_does_not_block_local_inventory() {
  use crate::schema::operations;

  let f = Fixture::new().await;
  let key = f.cargo().await;
  let pool = &f.state.inner.pool;
  let op = OperationDb::current("Cargo", &key, pool)
    .await
    .unwrap()
    .unwrap();
  assert_eq!(op.outcome.as_deref(), Some("completed"));
  run_query_owned(pool, (), move |conn| {
    transaction(conn, |conn| {
      diesel::update(operations::table.find(DbUuid(op.key)))
        .set(operations::node_name.eq("coordinator"))
        .execute(conn)?;
      Ok(())
    })
  })
  .await
  .unwrap();
  f.exit(&format!("{}-0-app", f.state.inner.config.hostname));
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  assert_eq!(
    OperationDb::current("Cargo", &key, pool)
      .await
      .unwrap()
      .unwrap()
      .key,
    op.key
  );
  f.cleanup().await;
}

#[ntex::test]
async fn destroy_rechecks_an_attached_slot_even_if_process_deletion_fails() {
  use std::sync::atomic::Ordering;
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let id = format!("{}-0-app", f.state.inner.config.hostname);
  let healthy = f.status(&key).await;
  let pending = &f.state.inner.pending_observations;
  let failed_delete = || {
    crate::system::finish_destroy(
      Err(IoError::interrupted("Process", "delete failed")),
      Some(&key),
      &f.state,
    )
  };
  f.docker.lock().unwrap().containers.remove(&id);
  // A 404 without a complete list is insufficient. Report the original
  // deletion error even if the readiness check also fails.
  f.docker
    .lock()
    .unwrap()
    .unavailable
    .insert("containers".into());
  assert_eq!(
    failed_delete().await.unwrap_err().context(),
    Some("Process")
  );
  assert_eq!(f.status(&key).await, healthy);
  // The Process is still attached and this pass has no sample for it.
  // Keep the destroy through a truncated list, without another event.
  {
    let mut docker = f.docker.lock().unwrap();
    docker.unavailable.clear();
    docker
      .omitted
      .insert(format!("{}-1-app", f.state.inner.config.hostname));
  }
  RuntimeInventory::default().finish(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, healthy);
  f.docker.lock().unwrap().omitted.clear();
  RuntimeInventory::default().finish(&f.state).await.unwrap();
  let failed = f.status(&key).await;
  assert_eq!(failed.actual, ObjPsStatusKind::Fail);
  assert_eq!(failed.health, ObjPsHealthStatusKind::Unhealthy);
  assert_eq!(failed.wanted, healthy.wanted);
  assert!(pending.cargo_lookups().is_empty());
  let requests = f.docker.lock().unwrap().requests.len();
  RuntimeInventory::default().finish(&f.state).await.unwrap();
  assert_eq!(f.docker.lock().unwrap().requests.len(), requests);
  assert_eq!(
    failed_delete().await.unwrap_err().context(),
    Some("Process")
  );
  assert!(
    ProcessDb::read_by_pk(&id, &f.state.inner.pool)
      .await
      .is_ok()
  );
  assert!(!pending.process_sync.load(Ordering::Relaxed));

  f.cargo_event(&key, &id, "destroy").await;
  assert!(pending.process_sync.load(Ordering::Relaxed));
  assert_eq!(f.status(&key).await, failed);
  f.cleanup().await;
}

#[ntex::test]
async fn deferred_destroy_retry_cannot_cross_a_successor_operation() {
  use crate::models::{CargoReadinessTrigger, DeferredCargoEvents};

  let f = Fixture::new().await;
  let key = f.cargo().await;
  let pool = &f.state.inner.pool;
  let op = OperationDb::current("Cargo", &key, pool)
    .await
    .unwrap()
    .unwrap();
  let id = format!("{}-0-app", f.state.inner.config.hostname);
  let before = f.status(&key).await;
  let pending = &f.state.inner.pending_observations;
  {
    let mut docker = f.docker.lock().unwrap();
    docker.containers.remove(&id);
    docker.unavailable.insert("containers".into());
  }
  let trigger = CargoReadinessTrigger::Deferred(DeferredCargoEvents {
    requires_scan: true,
    ..Default::default()
  });
  let result = cargo::reduce_runtime_readiness(
    &key,
    trigger,
    "deferred Docker events",
    &f.state,
    cargo::lifecycle_lock(&key).try_observe_owned().unwrap(),
  )
  .await;
  assert!(result.is_err());
  assert!(pending.cargo_lookups().contains_key(&key));
  assert!(pending.cargo_events().is_empty());

  // The successor reuses the attachment. Without an independent inventory
  // mismatch, the old removal must not start a check for the new operation.
  f.operation("Cargo", &key, op.incarnation_key, op.spec_key)
    .await;
  f.docker.lock().unwrap().unavailable.clear();
  let requests = f.docker.lock().unwrap().requests.len();
  RuntimeInventory::default().finish(&f.state).await.unwrap();
  assert_eq!(f.docker.lock().unwrap().requests.len(), requests);
  assert!(pending.cargo_lookups().is_empty());
  assert_eq!(f.status(&key).await, before);
  f.cleanup().await;
}

#[ntex::test]
async fn destroy_after_a_healthy_commit_rechecks_the_detached_slot() {
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let id = format!("{}-0-app", f.state.inner.config.hostname);
  f.set_status(&key, "start", "fail", "start").await;
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Start);
  f.docker.lock().unwrap().containers.remove(&id);
  f.cargo_event(&key, &id, "destroy").await;
  let failed = f.status(&key).await;
  assert_eq!(failed.actual, ObjPsStatusKind::Fail);
  assert_eq!(failed.health, ObjPsHealthStatusKind::Unhealthy);
  refresh_process_observations(&f.state).await.unwrap();
  let before = f.inventory_updates().await;
  assert_eq!(before, 2, "one inventory update and one detachment");
  f.cargo_event(&key, &id, "destroy").await;
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.inventory_updates().await, before);
  assert_eq!(f.status(&key).await, failed);
  f.cleanup().await;
}

async fn check_deferred_lookup_failures(f: &Fixture, key: &str, app: &str) {
  use crate::models::SqlUuid;
  use diesel::sql_types::{Nullable, TimestamptzSqlite};

  use crate::models::{CargoReadinessTrigger, DeferredCargoEvents};

  let pool = &f.state.inner.pool;
  let op = OperationDb::current("Cargo", key, pool)
    .await
    .unwrap()
    .unwrap();
  let (_, spec, _) = CargoDb::read_by_pk(key, pool).await.unwrap();
  let slot = CargoReplicaDb::runtime_slots(key, pool)
    .await
    .unwrap()
    .into_iter()
    .find(|(_, slot)| slot.process_key.as_deref() == Some(app))
    .unwrap()
    .1;
  let pending = &f.state.inner.pending_observations;
  let batch = || {
    CargoReadinessTrigger::Deferred(DeferredCargoEvents {
      ids: ["0-detached".to_owned(), app.to_owned()].into(),
      requires_scan: false,
    })
  };
  let check = |trigger| {
    cargo::reduce_runtime_readiness(
      key,
      trigger,
      "deferred Docker events",
      &f.state,
      cargo::lifecycle_lock(key).try_observe_owned().unwrap(),
    )
  };
  // Invalid timestamp text fails Chrono decoding. Make each
  // lookup fail on just this fixture, then restore the exact original row.
  let update = |table: &'static str,
                column: &'static str,
                id: uuid::Uuid,
                value: Option<chrono::DateTime<chrono::Utc>>| {
    run_query_owned(pool, (), move |conn| {
      transaction(conn, |conn| {
        let count = diesel::sql_query(format!(
          "UPDATE {table} SET {column} = \
              COALESCE(?, 'invalid-date') WHERE key = ?"
        ))
        .bind::<Nullable<TimestamptzSqlite>, _>(value)
        .bind::<SqlUuid, _>(DbUuid(id))
        .execute(conn)?;
        assert_eq!(count, 1);
        Ok(())
      })
    })
  };
  for (table, column, id, timestamp) in [
    ("operations", "accepted_at", op.key, op.accepted_at),
    ("specs", "created_at", spec.key, spec.created_at),
    (
      "cargo_replica_processes",
      "updated_at",
      slot.key,
      slot.updated_at,
    ),
  ] {
    let set = |value| update(table, column, id, value);
    f.set_status(key, "start", "fail", "start").await;
    let failed = f.status(key).await;
    set(None).await.unwrap();
    let result = check(batch()).await;
    set(Some(timestamp)).await.unwrap();
    assert!(result.is_err(), "{table} lookup succeeded");
    if table == "cargo_replica_processes" {
      // A newer event can fail at an earlier lookup. Keep the older,
      // more tightly fenced batch until its slots can be checked.
      let set_spec = |value| update("specs", "created_at", spec.key, value);
      set_spec(None).await.unwrap();
      let other = check(CargoReadinessTrigger::Container("detached")).await;
      set_spec(Some(spec.created_at)).await.unwrap();
      assert!(other.is_err());
    }
    assert_eq!(f.status(key).await, failed);
    refresh_process_observations(&f.state).await.unwrap();
    assert_eq!(
      f.status(key).await.actual,
      ObjPsStatusKind::Start,
      "{table}"
    );
    refresh_process_observations(&f.state).await.unwrap();
    assert!(pending.cargo_lookups().is_empty());
    assert!(pending.cargo_events().is_empty());

    if table == "operations" {
      // The destroy arrived before we could identify the operation. The
      // next successful lookup finds a successor still awaiting settlement.
      set(None).await.unwrap();
      let result = check(CargoReadinessTrigger::Destroy).await;
      set(Some(timestamp)).await.unwrap();
      assert!(result.is_err());
      check_pending_successor(f, &op, app).await;
      continue;
    }
    // A replacement operation may reuse exactly the same attachment.
    f.set_status(key, "start", "fail", "start").await;
    let failed = f.status(key).await;
    set(None).await.unwrap();
    let result = check(batch()).await;
    set(Some(timestamp)).await.unwrap();
    assert!(result.is_err());
    f.operation("Cargo", key, op.incarnation_key, spec.key)
      .await;
    refresh_process_observations(&f.state).await.unwrap();
    assert_eq!(f.status(key).await, failed, "successor after {table}");
    assert!(pending.cargo_lookups().is_empty());
    f.cargo_event(key, app, "start").await;
    assert_eq!(f.status(key).await.actual, ObjPsStatusKind::Start);
  }
}

async fn pending_start(f: &Fixture, previous: &OperationDb) -> OperationDb {
  let pool = &f.state.inner.pool;
  let key = &previous.resource_key;
  let owner = OperationOwner {
    key: uuid::Uuid::new_v4(),
    ..previous.owner()
  };
  let next = OperationDb::new(&owner, "Cargo", key, previous.spec_key, "start");
  let accepted = next.clone();
  run_query_owned(pool, (), move |conn| {
    transaction(conn, |conn| {
      let identity =
        operation::lock_incarnation(conn, accepted.incarnation_key)?;
      operation::accept_on_conn(conn, &identity, &accepted)
    })
  })
  .await
  .unwrap();
  next
}

#[ntex::test]
async fn delegated_start_returns_504_before_the_coordinator_times_out() {
  use nanocl_error::http_client::HttpClientError;
  use nanocl_stubs::node::{CargoReplicaTask, StartNodeCargoOperationParams};
  use nanocld_client::{ConnectOpts, NanocldClient};

  let f = Fixture::new().await;
  let key = f.cargo_with_replicas(1).await;
  let pool = &f.state.inner.pool;
  let previous = OperationDb::current("Cargo", &key, pool)
    .await
    .unwrap()
    .unwrap();
  let next = pending_start(&f, &previous).await;
  let replicas = CargoReplicaDb::list_by_cargo(&key, pool)
    .await
    .unwrap()
    .into_iter()
    .map(|r| CargoReplicaTask {
      key: r.key,
      ordinal: r.ordinal,
    })
    .collect();
  let state = f.state.clone();
  let server = web::test::server(async move |_| {
    web::App::<SystemState>::new()
      .configure(crate::services::ntex_config)
      .build_with(state.clone())
  });
  let client = NanocldClient::connect_to(&ConnectOpts {
    url: format!("http://{}", server.addr()),
    ..Default::default()
  })
  .unwrap();
  let lock = cargo::lifecycle_lock(&key);
  let observer = lock.clone().try_observe_owned().unwrap();
  let requests = f.docker.lock().unwrap().requests.len();
  let error = client
    .start_node_cargo_operation(&StartNodeCargoOperationParams {
      cargo_key: key.clone(),
      operation_key: next.key,
      incarnation_key: next.incarnation_key,
      spec_key: next.spec_key,
      replicas,
    })
    .await
    .unwrap_err();
  let HttpClientError::HttpError(response) = error else {
    panic!("expected an HTTP response before the transport timeout: {error}");
  };
  assert_eq!(response.status, ntex::http::StatusCode::GATEWAY_TIMEOUT);
  assert!(lock.mutation.try_lock().is_ok());
  drop(observer);
  assert_eq!(f.docker.lock().unwrap().requests.len(), requests);
  assert!(
    CargoDb::complete_operation(&next, "completed", None, (), pool)
      .await
      .unwrap()
  );
  drop(server);
  f.cleanup().await;
}

async fn check_pending_successor(
  f: &Fixture,
  previous: &OperationDb,
  app: &str,
) {
  use crate::models::{CargoReadinessTrigger, DeferredCargoEvents};
  use crate::repositories::cargo_operation::completion_fault::fail_next_completion;

  let pool = &f.state.inner.pool;
  let key = &previous.resource_key;
  let next = pending_start(f, previous).await;
  let complete =
    || CargoDb::complete_operation(&next, "completed", None, (), pool);
  let fault = fail_next_completion(key, "start");
  assert!(complete().await.is_err());
  assert!(fault.was_triggered());
  let before = f.status(key).await;
  let original = f.docker.lock().unwrap().containers.remove(app).unwrap();
  let requests = f.docker.lock().unwrap().requests.len();
  let pending = &f.state.inner.pending_observations;
  for pass in 0..2 {
    if pass == 1 {
      // Another mapped event arrives while the outcome is still unset.
      cargo::reduce_runtime_readiness(
        key,
        CargoReadinessTrigger::Deferred(DeferredCargoEvents {
          ids: [app.to_owned()].into(),
          requires_scan: false,
        }),
        "deferred Docker events",
        &f.state,
        cargo::lifecycle_lock(key).try_observe_owned().unwrap(),
      )
      .await
      .unwrap();
    }
    RuntimeInventory::default().finish(&f.state).await.unwrap();
    let lookups = pending.cargo_lookups();
    let (operation, events) = lookups[key].cargo.as_ref().unwrap();
    assert_eq!(*operation, Some(next.key));
    assert!(events.requires_scan);
    assert_eq!(events.ids.contains(app), pass == 1);
  }
  assert_eq!(f.docker.lock().unwrap().requests.len(), requests);
  assert_eq!(f.status(key).await, before);
  assert!(complete().await.unwrap());
  cargo::retry_pending_readiness(key, &f.state);
  // The settlement check reserves the observer before returning.
  drop(cargo::lifecycle_lock(key).observe_owned().await);
  assert_eq!(f.status(key).await.actual, ObjPsStatusKind::Fail);
  assert!(pending.cargo_lookups().is_empty());
  f.docker
    .lock()
    .unwrap()
    .containers
    .insert(app.to_owned(), original);
  f.cargo_event(key, app, "start").await;
  assert_eq!(f.status(key).await.actual, ObjPsStatusKind::Start);
}

#[ntex::test]
async fn destroy_survives_an_unreadable_cargo_spec() {
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let id = format!("{}-0-app", f.state.inner.config.hostname);
  let pool = &f.state.inner.pool;
  let (_, spec, _) = CargoDb::read_by_pk(&key, pool).await.unwrap();
  let set = |data: Value| {
    run_query_owned(pool, (), move |conn| {
      transaction(conn, |conn| {
        diesel::update(specs::table.find(DbUuid(spec.key)))
          .set(specs::data.eq(&data))
          .execute(conn)?;
        Ok(())
      })
    })
  };
  let before = f.status(&key).await;
  f.docker.lock().unwrap().containers.remove(&id);
  set(Value::Null).await.unwrap();
  let result =
    crate::system::finish_destroy(Ok(false), Some(&key), &f.state).await;
  set(spec.data).await.unwrap();
  assert!(result.is_err());
  assert_eq!(f.status(&key).await, before);
  // No Process evidence from this pass. Only the retained removal can
  // request a guarded inspection and list to confirm the missing app.
  RuntimeInventory::default().finish(&f.state).await.unwrap();
  let failed = f.status(&key).await;
  assert_eq!(failed.actual, ObjPsStatusKind::Fail);
  assert_eq!(failed.wanted, ObjPsStatusKind::Start);
  assert!(
    f.state
      .inner
      .pending_observations
      .cargo_lookups()
      .is_empty()
  );
  let requests = f.docker.lock().unwrap().requests.len();
  RuntimeInventory::default().finish(&f.state).await.unwrap();
  assert_eq!(f.docker.lock().unwrap().requests.len(), requests);
  assert_eq!(f.status(&key).await, failed);
  f.cleanup().await;
}

#[ntex::test]
async fn local_failure_checks_preserve_mapped_sibling_observations() {
  let mut f = Fixture::new().await;
  let key = f.cargo().await;
  let pool = f.state.inner.pool.clone();
  let node = f.state.inner.config.hostname.clone();
  let peer = f.add_peer().await;
  let app = format!("{node}-0-app");
  let sibling = format!("{node}-1-");
  let assign = |node: Option<String>| {
    let cargo = key.clone();
    run_query_owned(&pool, (), move |conn| {
      transaction(conn, |conn| {
        diesel::update(
          cargo_replicas::table
            .filter(cargo_replicas::cargo_key.eq(&cargo))
            .filter(cargo_replicas::ordinal.eq(1)),
        )
        .set(cargo_replicas::node_name.eq(&node))
        .execute(conn)?;
        Ok(())
      })
    })
  };
  let owner = peer.clone();
  let prefix = sibling.clone();
  run_query_owned(&pool, (), move |conn| {
    transaction(conn, |conn| {
      diesel::update(
        processes::table.filter(processes::key.like(format!("{prefix}%"))),
      )
      .set(processes::node_name.eq(&owner))
      .execute(conn)?;
      Ok(())
    })
  })
  .await
  .unwrap();
  assign(None).await.unwrap();
  f.docker
    .lock()
    .unwrap()
    .containers
    .retain(|id, _| !id.starts_with(&sibling));
  // The local trigger is attached, but the sibling assignment is not
  // available for this event. A subsequent scan must revalidate both.
  f.set_status(&key, "start", "fail", "start").await;
  f.cargo_event(&key, &app, "start").await;
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  assign(Some(peer.clone())).await.unwrap();
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Start);
  refresh_process_observations(&f.state).await.unwrap();
  assert!(f.state.inner.pending_observations.cargo_events().is_empty());
  check_deferred_lookup_failures(&f, &key, &app).await;
  let running = f.docker.lock().unwrap().containers[&app]["State"].clone();
  f.exit(&app);
  // A local failure is sufficient to disprove readiness. Local inventory
  // cannot prove recovery of a sibling assigned elsewhere.
  refresh_process_observations(&f.state).await.unwrap();
  let failed = f.status(&key).await;
  assert_eq!(failed.actual, ObjPsStatusKind::Fail);
  f.docker.lock().unwrap().containers.get_mut(&app).unwrap()["State"] = running;
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, failed);
  // A mapped event that cannot commit must be retried under the same
  // ownership, even if no more events arrive. Retry with fresh evidence.
  f.fail_recovery_event(&key, &app).await;
  let live = CargoDb::read_by_pk(&key, &pool).await.unwrap().0;
  f.operation("Cargo", &key, live.incarnation_key, live.spec_key)
    .await;
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, failed, "successor invalidates retry");
  f.fail_recovery_event(&key, &app).await;
  // Model an older scan about to prune this entry as already healthy.
  // Another event for the same ID registers while that scan is in flight.
  let stale = f.state.inner.pending_observations.cargo_events().clone();
  assert!(stale.contains_key(&key));
  f.fail_recovery_event(&key, &app).await;
  f.state.inner.pending_observations.discard_stale(stale);
  assert_eq!(f.status(&key).await, failed);
  f.docker.lock().unwrap().unavailable.insert(app.clone());
  assert!(refresh_process_observations(&f.state).await.is_err());
  assert_eq!(f.status(&key).await, failed);
  f.docker.lock().unwrap().unavailable.clear();
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Start);
  let events = f.events().await;
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.events().await, events);
  assert!(f.state.inner.pending_observations.cargo_events().is_empty());
  // A transiently unknown sibling is different from an identity conflict.
  // Recovery still needs the validated app trigger after the next inspection.
  f.set_status(&key, "start", "fail", "start").await;
  let sandbox = format!("{node}-0-_sandbox");
  f.docker
    .lock()
    .unwrap()
    .containers
    .get_mut(&sandbox)
    .unwrap()["State"]["Running"] = Value::Null;
  f.cargo_event(&key, &app, "start").await;
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  f.docker
    .lock()
    .unwrap()
    .containers
    .get_mut(&sandbox)
    .unwrap()["State"]["Running"] = json!(true);
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Start);
  refresh_process_observations(&f.state).await.unwrap();
  assert!(f.state.inner.pending_observations.cargo_events().is_empty());
  // Neither a 404 with an incomplete list nor a detached, still-present
  // sandbox can establish readiness. Once the same sandbox is confirmed,
  // inventory needs the mapped app event to check the sibling assignment.
  let slot = CargoReplicaDb::runtime_slots(&key, &pool)
    .await
    .unwrap()
    .into_iter()
    .find(|(_, slot)| slot.process_key.as_ref() == Some(&sandbox))
    .unwrap()
    .1
    .key;
  for detached in [false, true] {
    f.set_status(&key, "start", "fail", "start").await;
    let failed = f.status(&key).await;
    if detached {
      CargoReplicaProcessDb::clear_process(slot, &pool)
        .await
        .unwrap();
      f.cargo_event(&key, &app, "start").await;
      CargoReplicaProcessDb::attach_process(slot, &sandbox, &pool)
        .await
        .unwrap();
    } else {
      let runtime = {
        let mut docker = f.docker.lock().unwrap();
        docker.omitted.insert(app.clone());
        docker.containers.remove(&sandbox).unwrap()
      };
      f.cargo_event(&key, &app, "start").await;
      let mut docker = f.docker.lock().unwrap();
      docker.containers.insert(sandbox.clone(), runtime);
      docker.omitted.clear();
    }
    assert_eq!(f.status(&key).await, failed);
    refresh_process_observations(&f.state).await.unwrap();
    assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Start);
    refresh_process_observations(&f.state).await.unwrap();
    assert!(f.state.inner.pending_observations.cargo_events().is_empty());
  }
  // An app can recover while its sandbox is still down. The sandbox
  // recovers silently, so inventory needs the mapped app trigger.
  f.set_status(&key, "start", "fail", "start").await;
  let failed = f.status(&key).await;
  let running = f.docker.lock().unwrap().containers[&sandbox]["State"].clone();
  f.exit(&sandbox);
  f.cargo_event(&key, &app, "start").await;
  assert_eq!(f.status(&key).await, failed);
  f.docker
    .lock()
    .unwrap()
    .containers
    .get_mut(&sandbox)
    .unwrap()["State"] = running;
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Start);
  refresh_process_observations(&f.state).await.unwrap();
  assert!(f.state.inner.pending_observations.cargo_events().is_empty());
  // A start event can arrive before the first successful health probe.
  // Skip sibling inspections, but recover even if the healthy event is lost.
  f.set_status(&key, "start", "fail", "start").await;
  let failed = f.status(&key).await;
  let running = f.docker.lock().unwrap().containers[&app]["State"].clone();
  f.docker.lock().unwrap().containers.get_mut(&app).unwrap()["State"]["Health"] =
    json!({"Status":"starting"});
  let requests = f.docker.lock().unwrap().requests.len();
  f.cargo_event(&key, &app, "start").await;
  assert_eq!(f.docker.lock().unwrap().requests.len(), requests + 1);
  assert_eq!(f.status(&key).await, failed);
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, failed);
  f.docker.lock().unwrap().containers.get_mut(&app).unwrap()["State"] = running;
  refresh_process_observations(&f.state).await.unwrap();
  let recovered = f.status(&key).await;
  assert_eq!(recovered.actual, ObjPsStatusKind::Start);
  assert_eq!(recovered.health, ObjPsHealthStatusKind::Healthy);
  refresh_process_observations(&f.state).await.unwrap();
  assert!(f.state.inner.pending_observations.cargo_events().is_empty());
  // The mapped app event refreshed its own Process, but a different local
  // inspection failed before the status transaction. No second event follows.
  f.set_status(&key, "start", "fail", "start").await;
  f.docker
    .lock()
    .unwrap()
    .unavailable
    .insert(format!("{node}-0-_sandbox"));
  let error = f.try_cargo_event(&key, &app, "start").await.unwrap_err();
  assert!(error.to_string().contains("unavailable"), "{error}");
  f.docker.lock().unwrap().unavailable.clear();
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Start);
  // A detached sibling is neither proof of failure nor evidence of recovery.
  // It cannot mask a confirmed local exit or removal.
  ProcessDb::del_by_pk(&format!("{sibling}app"), &pool)
    .await
    .unwrap();
  f.cargo_event(&key, &app, "start").await;
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Start);
  let running = f.docker.lock().unwrap().containers[&app]["State"].clone();
  f.exit(&app);
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  f.cargo_event(&key, &app, "die").await;
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  f.docker.lock().unwrap().containers.get_mut(&app).unwrap()["State"] = running;
  f.cargo_event(&key, &app, "start").await;
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  f.set_status(&key, "start", "start", "starting").await;
  f.docker.lock().unwrap().containers.remove(&app);
  f.cargo_event(&key, &app, "destroy").await;
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  f.set_status(&key, "start", "start", "starting").await;
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  assert!(
    f.docker
      .lock()
      .unwrap()
      .requests
      .iter()
      .all(|path| !path.contains(&sibling))
  );
  f.cleanup().await;
  ProcessDb::del_by(
    &GenericFilter::new().r#where("node_name", GenericClause::Eq(peer.clone())),
    &pool,
  )
  .await
  .unwrap();
  NodeDb::del_by_pk(&peer, &pool).await.unwrap();
}

#[ntex::test]
async fn partial_failure_does_not_block_other_workloads_or_clear_intent() {
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let (vm, vmid) = f.vm().await;
  let id = format!("{}-1-_sandbox", f.state.inner.config.hostname);
  let healthy = f.status(&key).await;
  let running = f.status(&vm).await;
  f.exit(&id);
  f.exit(&vmid);
  f.docker.lock().unwrap().unavailable.extend([
    id.clone(),
    vmid.clone(),
    "containers".into(),
  ]);
  assert!(sync_processes(&f.state).await.is_err());
  assert!(refresh_process_observations(&f.state).await.is_err());
  assert_eq!(f.status(&key).await, healthy);
  assert_eq!(f.status(&vm).await, running);

  f.docker
    .lock()
    .unwrap()
    .unavailable
    .retain(|key| key == &id);
  assert!(sync_processes(&f.state).await.is_err());
  assert_eq!(f.status(&key).await, healthy);
  assert_eq!(f.status(&vm).await.actual, ObjPsStatusKind::Fail);
  f.docker.lock().unwrap().unavailable.clear();
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);

  f.set_status(&key, "stop", "stop", "stopping").await;
  f.set_status(&vm, "stop", "stop", "stopping").await;
  let stopped = f.status(&key).await;
  let vm_stopped = f.status(&vm).await;
  f.docker.lock().unwrap().containers.remove(&id);
  f.docker.lock().unwrap().containers.remove(&vmid);
  sync_processes(&f.state).await.unwrap();
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, stopped);
  assert_eq!(f.status(&vm).await, vm_stopped);
  f.cleanup().await;
}

#[ntex::test]
async fn busy_cargo_coalesces_events_before_mutation_admission() {
  use futures::FutureExt;
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let id = format!("{}-0-app", f.state.inner.config.hostname);
  let lock = cargo::lifecycle_lock(&key);
  let owner = lock.clone().lock_owned().await;
  f.docker.lock().unwrap().containers.remove(&id);
  for _ in 0..8 {
    f.cargo_event(&key, &id, "destroy").await;
  }
  let lists = || {
    f.docker
      .lock()
      .unwrap()
      .requests
      .iter()
      .filter(|r| r.ends_with("/containers/json"))
      .count()
  };
  assert_eq!(lists(), 0);

  // Hold the first recheck while another mutation reserves admission.
  let reached = Arc::new(Notify::new());
  let resume = Arc::new(Notify::new());
  f.docker.lock().unwrap().pause =
    Some(("containers".into(), 1, reached.clone(), resume.clone()));
  drop(owner);
  tokio::time::timeout(std::time::Duration::from_secs(10), reached.notified())
    .await
    .unwrap();
  let next = lock.clone().admit_owned(&CargoAdmission::Required);
  futures::pin_mut!(next);
  assert!(next.as_mut().now_or_never().is_none());
  // More events arrive during this check. They must schedule one follow-up
  // behind the waiting mutation, even when each deletion was a no-op.
  f.docker.lock().unwrap().pause =
    Some(("containers".into(), 1, reached.clone(), resume.clone()));
  for _ in 0..8 {
    crate::system::finish_destroy(Ok(false), Some(&key), &f.state)
      .await
      .unwrap();
  }
  resume.notify_one();
  let owner = next.await.unwrap();
  assert_eq!(lists(), 1, "only one recheck may precede the mutation");
  let failed = f.status(&key).await;
  assert_eq!(failed.actual, ObjPsStatusKind::Fail);
  drop(owner);
  tokio::time::timeout(std::time::Duration::from_secs(10), reached.notified())
    .await
    .unwrap();
  resume.notify_one();
  drop(lock.observe_owned().await);
  assert_eq!(lists(), 2);
  assert_eq!(f.status(&key).await, failed);
  f.cleanup().await;
}

#[ntex::test]
async fn deferred_events_revalidate_ids_and_check_for_sibling_loss() {
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let node = &f.state.inner.config.hostname;
  let app = format!("{node}-0-app");
  let ignored = format!("{node}-0-logs");
  let sibling = format!("{node}-1-app");
  let lock = cargo::lifecycle_lock(&key);
  let owner = lock.clone().lock_owned().await;
  // A queued event's label can claim an essential app, but only the
  // committed mapping counts. Neither the first nor the last ID qualifies.
  for id in [&ignored, &app, &app, &ignored] {
    f.cargo_event(&key, id, "start").await;
  }
  f.exit(&sibling);
  let reached = Arc::new(Notify::new());
  let resume = Arc::new(Notify::new());
  f.docker.lock().unwrap().pause =
    Some((sibling, 1, reached.clone(), resume.clone()));
  drop(owner);
  tokio::time::timeout(std::time::Duration::from_secs(10), reached.notified())
    .await
    .unwrap();
  resume.notify_one();
  drop(lock.observe_owned().await);
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  f.cleanup().await;
}

#[ntex::test]
async fn cargo_admission_waits_for_inventory_and_rejects_competing_mutations() {
  use futures::FutureExt;
  use nanocl_error::http::HttpError;
  use nanocl_stubs::system::NativeEventAction;

  let f = Fixture::new().await;
  let key = f.cargo().await;
  let id = format!("{}-0-app", f.state.inner.config.hostname);
  f.exit(&id);
  {
    let remove = || {
      crate::tasks::cargo::accept_task_with_operation(
        &key,
        NativeEventAction::Destroying,
        &f.state,
        |_, _| async {
          // Reaching preparation proves admission. Stop before accepting
          // an actual delete so this test never mutates Docker.
          Err(HttpError::bad_request("test reached preparation"))
        },
      )
    };
    let request = remove();
    futures::pin_mut!(request);
    f.during_confirmation(&id, 2, async {
      assert!(request.as_mut().now_or_never().is_none());
      let conflict = remove().await.unwrap_err();
      assert_eq!(conflict.status.as_u16(), 409);
      assert_eq!(conflict.msg, "A Cargo lifecycle action is active");
    })
    .await;
    assert_eq!(request.await.unwrap_err().status.as_u16(), 400);
  }
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  assert!(cargo::lifecycle_lock(&key).try_lock_owned().is_ok());
  f.cleanup().await;
}

#[ntex::test]
async fn cargo_rechecks_live_slots_and_fences_same_spec_successors() {
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let id = format!("{}-0-app", f.state.inner.config.hostname);
  let healthy = f.status(&key).await;
  let original = f.docker.lock().unwrap().containers[&id]["State"].clone();
  f.exit(&id);
  f.during_confirmation(&id, 2, async {
    assert!(cargo::lifecycle_lock(&key).try_lock_owned().is_err());
    f.docker.lock().unwrap().containers.get_mut(&id).unwrap()["State"] =
      original;
  })
  .await;
  assert_eq!(f.status(&key).await, healthy);

  f.exit(&id);
  let live = CargoDb::read_by_pk(&key, &f.state.inner.pool)
    .await
    .unwrap()
    .0;
  f.during_confirmation(&id, 2, async {
    // The local guard serializes this daemon. Simulate a durable successor
    // with an identical status, revision and incarnation at commit time.
    f.operation("Cargo", &key, live.incarnation_key, live.spec_key)
      .await;
  })
  .await;
  assert_eq!(f.status(&key).await, healthy);
  f.during_confirmation(&id, 2, async {
    ProcessDb::del_by_pk(&id, &f.state.inner.pool)
      .await
      .unwrap();
  })
  .await;
  assert_eq!(f.status(&key).await, healthy);

  // The slot is now detached. A complete list proves the removal, but
  // a successor accepted during that request still owns the status.
  f.docker.lock().unwrap().containers.remove(&id);
  f.during_confirmation("containers", 1, async {
    f.operation("Cargo", &key, live.incarnation_key, live.spec_key)
      .await;
  })
  .await;
  assert_eq!(f.status(&key).await, healthy);
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  f.cleanup().await;
}

#[ntex::test]
async fn inventory_preserves_rollout_ownership_and_failed_update_evidence() {
  use crate::models::{DistributedMutexDb, DistributedMutexPartial};

  let f = Fixture::new().await;
  let key = f.cargo().await;
  let pool = &f.state.inner.pool;
  let (live, spec, status) = CargoDb::read_by_pk(&key, pool).await.unwrap();
  let mut declaration = spec.try_to_cargo_spec().unwrap();
  declaration.containers[0].container_config.image = Some("replacement".into());
  let revision =
    SpecDb::try_from_cargo_spec(&key, vars::VERSION, &declaration).unwrap();
  let cargo = CargoDb::transform((live, spec, status)).unwrap();
  let mut owner = OperationDb::current("Cargo", &key, pool)
    .await
    .unwrap()
    .unwrap()
    .owner();
  owner.key = DistributedMutexDb::create_from(
    DistributedMutexPartial {
      action: "update".into(),
      resource_kind: "Cargo".into(),
      resource_key: key.clone(),
      node_key: owner.node_name.clone(),
      acquired_by: "inventory".into(),
    },
    pool,
  )
  .await
  .unwrap()
  .key;
  let update = OperationDb::new(&owner, "Cargo", &key, revision.key, "update");
  CargoDb::accept_operation(&cargo, Some(revision), update.clone(), (), pool)
    .await
    .unwrap();
  let pending = f.status(&key).await;
  sync_processes(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, pending);
  assert!(
    OperationDb::current("Cargo", &key, pool)
      .await
      .unwrap()
      .unwrap()
      .outcome
      .is_none()
  );

  assert!(
    CargoDb::finish_operation(
      &update,
      ObjPsStatusUpdate {
        actual: Some("fail".into()),
        health: Some("unhealthy".into()),
        ..Default::default()
      },
      "interrupted",
      Some(json!({"Failure":"candidate failed"})),
      (),
      pool
    )
    .await
    .unwrap()
  );
  let failed = f.status(&key).await;
  assert_eq!(failed.prev_actual, ObjPsStatusKind::Updating);
  let operation = OperationDb::current("Cargo", &key, pool)
    .await
    .unwrap()
    .unwrap();
  let slots = CargoReplicaDb::runtime_slots(&key, pool).await.unwrap();
  refresh_process_observations(&f.state).await.unwrap();
  sync_processes(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, failed);
  assert_eq!(
    OperationDb::current("Cargo", &key, pool).await.unwrap(),
    Some(operation)
  );
  assert_eq!(
    CargoReplicaDb::runtime_slots(&key, pool).await.unwrap(),
    slots
  );
  assert_eq!(
    CargoDb::read_by_pk(&key, pool).await.unwrap().0.spec_key,
    update.spec_key
  );
  f.cleanup().await;
}

#[ntex::test]
async fn cargo_ignores_unknown_health_candidates_and_conflicting_generations() {
  let f = Fixture::new().await;
  let key = f.cargo().await;
  let id = format!("{}-0-app", f.state.inner.config.hostname);
  let healthy = f.status(&key).await;
  let original = f.docker.lock().unwrap().containers[&id].clone();
  for health in [Value::Null, json!({}), json!({"Status":"none"})] {
    f.docker.lock().unwrap().containers.get_mut(&id).unwrap()["State"]["Health"] =
      health;
    refresh_process_observations(&f.state).await.unwrap();
    assert_eq!(f.status(&key).await, healthy);
  }
  f.exit(&id);
  f.docker.lock().unwrap().containers.get_mut(&id).unwrap()["State"]["Restarting"] =
    json!(true);
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, healthy);
  for label in [
    cargo::LABEL_INCARNATION,
    cargo::LABEL_SPEC,
    cargo::LABEL_OPERATION,
    LABEL_REPLICA,
  ] {
    let mut invalid = original.clone();
    invalid["Config"]["Labels"][label] = json!(uuid::Uuid::new_v4());
    f.docker
      .lock()
      .unwrap()
      .containers
      .insert(id.clone(), invalid);
    f.exit(&id);
    assert!(refresh_process_observations(&f.state).await.is_err());
    assert_eq!(f.status(&key).await, healthy, "{label}");
    let stored = ProcessDb::read_by_pk(&id, &f.state.inner.pool)
      .await
      .unwrap();
    assert_eq!(
      stored.data["Config"]["Labels"],
      original["Config"]["Labels"]
    );
  }
  // Matching cached labels alone are insufficient. Even with the correct
  // incarnation and operation, the revision must be the one it accepted.
  let mut invalid = original.clone();
  invalid["Config"]["Labels"][cargo::LABEL_SPEC] = json!(uuid::Uuid::new_v4());
  f.docker
    .lock()
    .unwrap()
    .containers
    .insert(id.clone(), invalid.clone());
  f.exit(&id);
  sync_process(
    &key,
    "cargo",
    &serde_json::from_value(invalid).unwrap(),
    &f.state,
  )
  .await
  .unwrap();
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, healthy);
  sync_process(
    &key,
    "cargo",
    &serde_json::from_value(original.clone()).unwrap(),
    &f.state,
  )
  .await
  .unwrap();
  for suffix in ["candidate.c", "tmp.c"] {
    let mut renamed = original.clone();
    renamed["Name"] = json!(format!("/{id}.{suffix}"));
    f.docker
      .lock()
      .unwrap()
      .containers
      .insert(id.clone(), renamed);
    f.exit(&id);
    refresh_process_observations(&f.state).await.unwrap();
    assert_eq!(f.status(&key).await, healthy, "{suffix}");
  }
  f.docker.lock().unwrap().containers.remove(&id);
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  f.cleanup().await;
}

fn vm_event(
  key: &str,
  id: &str,
  action: &str,
  time: &str,
) -> bollard_next::models::EventMessage {
  let time = time
    .parse::<chrono::DateTime<chrono::Utc>>()
    .unwrap()
    .timestamp_nanos_opt()
    .unwrap();
  serde_json::from_value(json!({
    "Type": "container", "Action": action, "timeNano": time,
    "Actor": {"ID": id, "Attributes": {
      "io.nanocl": "true", (LABEL_KIND): "vm", "io.nanocl.v": key,
      "name": format!("{key}.v")
    }}
  }))
  .unwrap()
}

#[ntex::test]
async fn vm_start_updates_the_run_restored_from_a_missing_process() {
  let f = Fixture::new().await;
  let (key, id) = f.vm().await;
  let pool = &f.state.inner.pool;
  f.set_status(&key, "start", "fail", "start").await;
  ProcessDb::del_by_pk(&id, pool).await.unwrap();
  let started = "2026-01-01T00:00:03Z";
  let event = vm_event(&key, &id, "start", started);
  f.during_inspection(
    &format!("{key}.v"),
    2,
    crate::system::exec_docker(&event, &f.state),
    async {
      let inserted = ProcessDb::read_by_pk(&id, pool).await.unwrap();
      assert_eq!(inserted.data["State"]["StartedAt"], "2026-01-01T00:00:01Z");
      f.docker.lock().unwrap().containers.get_mut(&id).unwrap()["State"]["StartedAt"] = json!(started);
    },
  ).await;
  let stored = ProcessDb::read_by_pk(&id, pool).await.unwrap();
  assert_eq!(stored.data["State"]["StartedAt"], started);
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Start);
  f.cleanup().await;
}

#[ntex::test]
async fn vm_restoration_retries_once_and_preserves_a_second_conflict() {
  for twice in [false, true] {
    let f = Fixture::new().await;
    let (key, id) = f.vm().await;
    let pool = &f.state.inner.pool;
    f.set_status(&key, "start", "fail", "start").await;
    let failed = f.status(&key).await;
    ProcessDb::del_by_pk(&id, pool).await.unwrap();

    let latest = "2026-01-01T00:00:05Z";
    let advance = async |started: &str, competing_write: Option<u32>| {
      if let Some(count) = competing_write {
        f.update_restart_count(&id, count).await;
      }
      let mut docker = f.docker.lock().unwrap();
      docker.containers.get_mut(&id).unwrap()["State"]["StartedAt"] =
        json!(started);
    };
    // The name lookup restores run one. Change the Process while Docker
    // is confirming run two. Only a fresh inspection can see run three.
    f.during_inspections(
      &format!("{key}.v"),
      2,
      async {
        let result = refresh_process_observations(&f.state).await;
        if twice {
          let error = result.unwrap_err();
          assert_eq!(error.inner.kind(), std::io::ErrorKind::WouldBlock);
          assert!(
            error
              .to_string()
              .contains("changed again during restoration")
          );
        } else {
          result?;
        }
        Ok(())
      },
      [
        advance("2026-01-01T00:00:03Z", Some(1)),
        advance(latest, twice.then_some(2)),
      ],
    )
    .await;
    let path = format!("/containers/{key}.v/json");
    assert_eq!(
      f.docker
        .lock()
        .unwrap()
        .requests
        .iter()
        .filter(|req| req.ends_with(&path))
        .count(),
      3
    );
    if twice {
      let competing = ProcessDb::read_by_pk(&id, pool).await.unwrap();
      assert_eq!(competing.data["RestartCount"], 2);
      assert_eq!(competing.data["State"]["StartedAt"], "2026-01-01T00:00:01Z");
      assert_eq!(f.status(&key).await, failed);
      refresh_process_observations(&f.state).await.unwrap();
    }
    let stored = ProcessDb::read_by_pk(&id, pool).await.unwrap();
    assert_eq!(stored.data["State"]["StartedAt"], latest);
    assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Start);
    assert_eq!(f.events().await.iter().filter(|a| *a == "start").count(), 1);
    f.cleanup().await;
  }
}

#[ntex::test]
async fn vm_start_during_confirmation_defers_a_stop_or_abandoned_restart() {
  let f = Fixture::new().await;
  let (key, id) = f.vm().await;
  let pool = &f.state.inner.pool;
  let mut running = f.docker.lock().unwrap().containers[&id]["State"].clone();
  f.set_status(&key, "stop", "stopping", "start").await;
  let stopping = f.status(&key).await;
  f.exit(&id);
  let event = vm_event(&key, &id, "start", "2026-01-01T00:00:03Z");
  let mut start = Box::pin(crate::system::exec_docker(&event, &f.state));
  // Deliver the start while the last reply still describes the stopped
  // guest. Hold the event future before its Process write.
  f.during_confirmation(&id, 3, async {
    assert!(futures::poll!(&mut start).is_pending());
  })
  .await;
  assert_eq!(f.status(&key).await, stopping);
  running["StartedAt"] = json!("2026-01-01T00:00:03Z");
  f.docker.lock().unwrap().containers.get_mut(&id).unwrap()["State"] =
    running.clone();
  start.await.unwrap();
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, stopping);
  f.exit(&id);
  {
    let mut docker = f.docker.lock().unwrap();
    let exited = &mut docker.containers.get_mut(&id).unwrap()["State"];
    exited["StartedAt"] = json!("2026-01-01T00:00:03Z");
    exited["FinishedAt"] = json!("2026-01-01T00:00:04Z");
  }
  refresh_process_observations(&f.state).await.unwrap();
  let stopped = VmDb::transform_read_by_pk(&key, pool).await.unwrap();
  assert_eq!(stopped.status.actual, ObjPsStatusKind::Stop);
  assert_eq!(stopped.status.wanted, ObjPsStatusKind::Stop);

  // An accepted restart has a durable owner. The recovery scan must leave
  // that exact operation pending and settle it on the next fresh check.
  let (accepted, operation, owner) =
    vm::recovery::tests::accept(&stopped, "restart", None, &f.state).await;
  drop(owner);
  let event = vm_event(&key, &id, "start", "2026-01-01T00:00:05Z");
  let mut start = Box::pin(crate::system::exec_docker(&event, &f.state));
  f.during_inspection(
    &id,
    2,
    async {
      assert!(!vm::recovery::recover_one(&operation, &f.state).await?);
      Ok(())
    },
    async {
      assert!(futures::poll!(&mut start).is_pending());
    },
  )
  .await;
  assert_eq!(f.status(&key).await, accepted.status);
  assert_eq!(
    OperationDb::current("Vm", &key, pool)
      .await
      .unwrap()
      .as_ref(),
    Some(&operation)
  );
  running["StartedAt"] = json!("2026-01-01T00:00:05Z");
  f.docker.lock().unwrap().containers.get_mut(&id).unwrap()["State"] = running;
  start.await.unwrap();
  assert!(
    vm::recovery::recover_one(&operation, &f.state)
      .await
      .unwrap()
  );
  let current = OperationDb::current("Vm", &key, pool)
    .await
    .unwrap()
    .unwrap();
  assert_eq!(current.key, operation.key);
  assert_eq!(current.outcome.as_deref(), Some("interrupted"));
  assert_eq!(
    current.diagnostic.unwrap()["StartedAt"],
    "2026-01-01T00:00:05Z"
  );
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Start);
  f.cleanup().await;
}

#[ntex::test]
async fn vm_events_and_inventory_agree_on_the_current_run() {
  let f = Fixture::new().await;
  let (key, id) = f.vm().await;
  let event = |action: &str, time: &str| vm_event(&key, &id, action, time);
  // The initial run started at 00:00:01. A queued exit for an earlier
  // run cannot report this one as failed, even when it too has exited.
  let mut running = f.docker.lock().unwrap().containers[&id]["State"].clone();
  f.exit(&id);
  let started = f.status(&key).await;
  crate::system::exec_docker(&event("die", "2026-01-01T00:00:00Z"), &f.state)
    .await
    .unwrap();
  assert_eq!(f.status(&key).await, started);
  f.docker.lock().unwrap().containers.get_mut(&id).unwrap()["State"]["ExitCode"] =
    json!(1);
  let event_inspections = || {
    let path = format!("/containers/{id}/json");
    f.docker
      .lock()
      .unwrap()
      .requests
      .iter()
      .filter(|req| req.ends_with(&path))
      .count()
  };
  // Give inventory the first write while Docker is answering each event.
  // Both handlers must retry the rejected snapshot using current evidence.
  f.during_inspection(
    &id,
    1,
    crate::system::exec_docker(&event("die", "2026-01-01T00:00:02Z"), &f.state),
    f.update_restart_count(&id, 1),
  )
  .await;
  assert_eq!(event_inspections(), 2);
  let failed = f.status(&key).await;
  assert_eq!(failed.actual, ObjPsStatusKind::Fail);
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, failed);

  running["StartedAt"] = json!("2026-01-01T00:00:03Z");
  f.docker.lock().unwrap().containers.get_mut(&id).unwrap()["State"] = running;
  crate::system::exec_docker(&event("start", "2026-01-01T00:00:01Z"), &f.state)
    .await
    .unwrap();
  assert_eq!(f.status(&key).await, failed);
  // A matching running container alone cannot date a queued start event.
  let mut untimed = event("start", "2026-01-01T00:00:03Z");
  untimed.time_nano = None;
  crate::system::exec_docker(&untimed, &f.state)
    .await
    .unwrap();
  assert_eq!(f.status(&key).await, failed);
  // The valid start must refresh the run before committing its status.
  f.docker.lock().unwrap().containers.get_mut(&id).unwrap()["State"]["StartedAt"] =
    json!("2026-01-01T00:00:04Z");
  f.during_inspection(
    &id,
    1,
    crate::system::exec_docker(
      &event("start", "2026-01-01T00:00:04Z"),
      &f.state,
    ),
    f.update_restart_count(&id, 2),
  )
  .await;
  assert_eq!(event_inspections(), 2);
  let resumed = f.status(&key).await;
  assert_eq!(resumed.actual, ObjPsStatusKind::Start);
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await, resumed);
  // Count lifecycle events separately from the per-Process notifications.
  let filter = GenericFilter::new().r#where(
    "reporting_node",
    GenericClause::Eq(f.state.inner.config.hostname.clone()),
  );
  let mut actions = EventDb::read_by(&filter, &f.state.inner.pool)
    .await
    .unwrap()
    .into_iter()
    .filter(|event| {
      event.related.is_none()
        && event
          .actor
          .as_ref()
          .is_some_and(|actor| actor["Key"] == key)
    })
    .map(|event| event.action)
    .collect::<Vec<_>>();
  actions.sort();
  assert_eq!(actions, ["die", "start"]);
  f.cleanup().await;
}

#[ntex::test]
async fn vm_exit_rechecks_the_stored_run_but_allows_unrelated_process_updates()
{
  let f = Fixture::new().await;
  let (key, id) = f.vm().await;
  let started = f.status(&key).await;
  let pool = &f.state.inner.pool;
  let mut restarted = f.docker.lock().unwrap().containers[&id].clone();
  restarted["State"]["StartedAt"] = json!("2026-01-01T00:00:03Z");
  f.exit(&id);
  let mut exited_again = restarted.clone();
  exited_again["State"]["Status"] = json!("exited");
  exited_again["State"]["Running"] = json!(false);
  exited_again["State"]["FinishedAt"] = json!("2026-01-01T00:00:04Z");
  // The final Docker reply describes the earlier exit. A concurrent
  // event already recorded the next run, which may itself have exited.
  for (newer, missing) in [(restarted, false), (exited_again, true)] {
    if missing {
      ProcessDb::del_by_pk(&id, pool).await.unwrap();
    }
    // A missing row skips the ordinary first inspection. The guarded
    // lookup must restore it before the last immutable-ID inspection.
    f.during_confirmation(&id, if missing { 2 } else { 3 }, async {
      let row = ProcessDb::read_by_pk(&id, pool).await.unwrap();
      let instance = serde_json::from_value(newer).unwrap();
      assert_eq!(
        update_process_observation(&row, &row.name, &instance, &f.state)
          .await
          .unwrap(),
        ProcessObservationUpdate::Stored
      );
    })
    .await;
    assert_eq!(f.status(&key).await, started);
    assert!(!f.events().await.iter().any(|action| action == "die"));
  }
  // Deletion during confirmation invalidates the run. The next pass
  // restores the row and can commit an independently confirmed exit.
  f.during_confirmation(&id, 3, async {
    ProcessDb::del_by_pk(&id, pool).await.unwrap();
  })
  .await;
  assert_eq!(f.status(&key).await, started);
  // A new Process timestamp alone must not veto an otherwise valid exit.
  f.during_confirmation(&id, 2, f.update_restart_count(&id, 2))
    .await;
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  assert_eq!(f.events().await.iter().filter(|a| *a == "die").count(), 1);
  f.cleanup().await;
}

#[ntex::test]
async fn vm_exit_removal_and_reuse_require_the_current_incarnation() {
  let f = Fixture::new().await;
  let (key, id) = f.vm().await;
  let pool = &f.state.inner.pool;
  let old = f.docker.lock().unwrap().containers[&id].clone();
  f.exit(&id);
  let before = f.status(&key).await;
  let live = VmDb::read_by_pk(&key, pool).await.unwrap().0;
  f.during_confirmation(&id, 3, async {
    f.operation("Vm", &key, live.incarnation_key, live.spec_key)
      .await;
  })
  .await;
  assert_eq!(f.status(&key).await, before);
  // Replace the canonical Process after the name lookup and the ownership
  // check but while Docker is confirming the original immutable ID.
  let mut replacement = ProcessDb::read_by_pk(&id, pool).await.unwrap();
  replacement.key = format!("{id}-replacement");
  replacement.data["Id"] = json!(replacement.key);
  let replacement_id = replacement.key.clone();
  f.during_confirmation(&id, 3, async {
    ProcessDb::del_by_pk(&id, pool).await.unwrap();
    ProcessDb::create_from(replacement, pool).await.unwrap();
  })
  .await;
  assert_eq!(f.status(&key).await, before);
  ProcessDb::del_by_pk(&replacement_id, pool).await.unwrap();
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  f.docker
    .lock()
    .unwrap()
    .containers
    .insert(id.clone(), old.clone());
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Start);

  VmDb::clear_by_pk(&key, pool).await.unwrap();
  let (_, replacement) = f.vm().await;
  let current = f.docker.lock().unwrap().containers[&replacement].clone();
  assert_ne!(
    old["Config"]["Labels"]["io.nanocl.vm-spec"],
    current["Config"]["Labels"]["io.nanocl.vm-spec"]
  );
  f.docker.lock().unwrap().containers.remove(&replacement);
  f.docker.lock().unwrap().containers.insert(id.clone(), old);
  f.exit(&id);
  let newer = f.status(&key).await;
  assert!(refresh_process_observations(&f.state).await.is_err());
  assert_eq!(f.status(&key).await, newer);
  f.docker.lock().unwrap().containers.remove(&id);
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Fail);
  f.set_status(&key, "stop", "stopping", "start").await;
  refresh_process_observations(&f.state).await.unwrap();
  assert_eq!(f.status(&key).await.actual, ObjPsStatusKind::Stop);
  f.cleanup().await;
}
