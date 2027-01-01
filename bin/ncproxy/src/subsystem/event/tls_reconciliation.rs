//! Exercise the real client, secret event handler, timers and nginx -t against
//! disposable dependencies. The mock daemon only listens on loopback.
use std::{
  cell::RefCell,
  collections::{BTreeSet, HashMap},
  fs,
  process::Command,
  sync::Mutex,
};

use futures::channel::{mpsc, oneshot};
use nanocld_client::{
  ConnectOpts,
  stubs::{
    config::DaemonConfig, proxy::ResourceProxyRule, system::HostInfo,
    vm::VmInspect,
  },
};
use ntex::{http::StatusCode, web};
use serde_json::{Value, json};

use super::*;
use crate::utils::{
  nginx, resource,
  tests::{TestConfig, isolated_test_state},
};

const SECRET: &str = "/secrets/origin/inspect";
const ORIGIN: &str = "/vms/global.origin/inspect";
const OTHER: &str = "/vms/global.other/inspect";

#[derive(Default)]
struct Daemon {
  replies: HashMap<&'static str, (StatusCode, Value)>,
  // Capture the next secret response before waiting, as if its reply were in flight.
  pause_secret: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
}

async fn inspect(request: web::HttpRequest) -> web::HttpResponse {
  let path = request.path().strip_prefix("/v0.0").unwrap();
  let ((status, body), pause) = {
    let mut daemon = request
      .app_value::<Arc<Mutex<Daemon>>>()
      .unwrap()
      .lock()
      .unwrap();
    let reply = daemon.replies.get(path).cloned().unwrap_or_else(|| {
      (StatusCode::NOT_FOUND, json!({"msg": "dependency absent"}))
    });
    let pause = if path == SECRET {
      daemon.pause_secret.take()
    } else {
      None
    };
    (reply, pause)
  };
  if let Some((captured, release)) = pause {
    captured.send(()).unwrap();
    release.await.unwrap();
  }
  web::HttpResponse::builder(status).json(&body)
}

struct Fixture {
  pending: RefCell<BTreeSet<String>>,
  daemon: Arc<Mutex<Daemon>>,
  state: SystemStateRef,
  directory: TestConfig,
  _server: web::test::TestServer,
}

impl Fixture {
  async fn new() -> Self {
    let daemon = Arc::new(Mutex::new(Daemon::default()));
    let daemon_ref = Arc::clone(&daemon);
    let server = web::test::server(async move |_| {
      web::App::new()
        .with_config(web::WebAppConfig::new().set_value(daemon_ref.clone()))
        .default_service(web::route().to(inspect))
    });
    let client = NanocldClient::connect_to(&ConnectOpts {
      url: format!("http://127.0.0.1:{}", server.addr().port()),
      version: Some("v0.0".into()),
      ..Default::default()
    })
    .unwrap();
    let (state, directory) = isolated_test_state(client).await;
    state.accepted_rules.lock().await.initialize(Vec::new());
    let fixture = Self {
      pending: RefCell::default(),
      daemon,
      state,
      directory,
      _server: server,
    };
    let node = std::env::var("NANOCL_NODE").unwrap_or_else(|_| "node".into());
    fixture.reply(
      "/info",
      StatusCode::OK,
      json!(HostInfo {
        docker: Default::default(),
        network: Default::default(),
        host_gateway: "127.0.0.1".into(),
        config: DaemonConfig {
          hostname: node.clone(),
          ..Default::default()
        }
      }),
    );
    for (name, path) in [("origin", ORIGIN), ("other", OTHER)] {
      let mut vm = VmInspect::default();
      vm.spec.vm_key = format!("global.{name}");
      vm.instances.push(serde_json::from_value(json!({
        "Key": name, "Name": name, "Kind": "vm", "KindKey": vm.spec.vm_key,
        "NodeName": node, "CreatedAt": "2026-01-01T00:00:00Z", "UpdatedAt": "2026-01-01T00:00:00Z",
        "Data": {"State": {"Status": "running"}, "HostConfig": {"NetworkMode": "host"}}
      })).unwrap());
      fixture.reply(path, StatusCode::OK, json!(vm));
    }
    fixture
  }

  async fn rebuild(&self) -> IoResult<()> {
    resource::rebuild_all_rules(&self.state, &mut BTreeSet::new()).await
  }

  async fn handle(&self, event: &Event) -> IoResult<()> {
    on_event(event, &self.state, &self.pending).await
  }

  fn reply(&self, path: &'static str, status: StatusCode, body: Value) {
    self
      .daemon
      .lock()
      .unwrap()
      .replies
      .insert(path, (status, body));
  }

  fn secret(&self, data: &Value) {
    self.reply(SECRET, StatusCode::OK, tls_secret("origin", data));
  }

  fn issue_certificate(&self) -> Value {
    let dir = &self.directory.state_dir;
    let output = Command::new("openssl")
      .current_dir(dir)
      .args([
        "req",
        "-x509",
        "-newkey",
        "ec",
        "-pkeyopt",
        "ec_paramgen_curve:prime256v1",
        "-nodes",
        "-subj",
        "/CN=origin.test",
        "-days",
        "1",
        "-out",
        "fixture.crt",
        "-keyout",
        "fixture.key",
      ])
      .output()
      .unwrap();
    assert!(
      output.status.success(),
      "{}",
      String::from_utf8_lossy(&output.stderr)
    );
    json!({"Certificate": fs::read_to_string(dir.join("fixture.crt")).unwrap(),
      "CertificateKey": fs::read_to_string(dir.join("fixture.key")).unwrap()})
  }

  fn site(&self) -> String {
    fs::read_to_string(
      self.directory.state_dir.join("sites-enabled/routing.conf"),
    )
    .unwrap()
  }

  fn active_cert(&self) -> String {
    fs::read_to_string(self.directory.state_dir.join("secrets/origin.cert"))
      .unwrap()
  }

  fn pause_secret(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
    let (captured, wait) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    self.daemon.lock().unwrap().pause_secret = Some((captured, resume));
    (wait, release)
  }
}

fn tls_secret(name: &str, data: &Value) -> Value {
  json!({
    "Name": name, "Kind": "nanocl.io/tls", "Immutable": false,
    "CreatedAt": "2026-01-01T00:00:00Z", "UpdatedAt": "2026-01-01T00:00:00Z", "Data": data
  })
}

fn declaration(ssl: Option<&str>) -> ResourceProxyRule {
  serde_json::from_value(json!({"Rules": [{"Network": "Local", "Domain": "routes.test", "Locations": [
    {"Path": "/", "Target": {"Url": "http://127.0.0.1:8000"}},
    {"Path": "/private", "Target": {"Key": "global.origin.v", "Port": 8443, "Ssl": ssl}},
    {"Path": "/other", "Target": {"Key": "global.other.v", "Port": 8080}}
  ]}]})).unwrap()
}

fn event(action: NativeEventAction, key: &str) -> Event {
  serde_json::from_value(json!({
    "Key": "00000000-0000-0000-0000-000000000000", "CreatedAt": "2026-01-01T00:00:00Z",
    "ExpiresAt": "2026-01-01T00:00:00Z", "ReportingNode": "node", "ReportingController": "nanocl.io/core",
    "Kind": "normal", "Action": action.to_string(), "Reason": action.to_string(),
    "Actor": {"Kind": EventActorKind::Secret, "Key": key}
  })).unwrap()
}

fn assert_closed(site: &str, path: &str) {
  let location = site
    .split_once(&format!("location {path} {{"))
    .unwrap()
    .1
    .split_once('}')
    .unwrap()
    .0;
  assert!(location.contains("return 503;"));
  assert!(!location.contains("proxy_pass"));
  assert!(site.contains("proxy_pass http://127.0.0.1:8000"));
}

#[ntex::test]
async fn secret_destroy_during_inventory_outage_survives_until_bootstrap() {
  use nanocld_client::stubs::resource::{Resource, ResourceSpec};

  for recreate_before_bootstrap in [false, true] {
    let fixture = Fixture::new().await;
    let state = &fixture.state;
    let rule = declaration(Some("origin"));
    let first = fixture.issue_certificate();
    fixture.secret(&first);
    nginx::add_rule("routing", &rule, state).await.unwrap();
    let saved = fixture.site();
    assert!(saved.starts_with("# ncproxy-upstream-tls: 1\n"));
    assert!(saved.contains("proxy_pass https://global.origin-8443-vm/;"));

    // Model a restarted controller with the same store and no loaded inventory.
    *state.accepted_rules.lock().await = Default::default();
    fixture.reply(
      "/resources",
      StatusCode::SERVICE_UNAVAILABLE,
      json!({"msg":"retry"}),
    );
    fixture.reply(
      SECRET,
      StatusCode::SERVICE_UNAVAILABLE,
      json!({"msg":"retry"}),
    );
    assert!(
      fixture
        .handle(&event(NativeEventAction::Destroy, "origin"))
        .await
        .is_err()
    );
    assert!(
      fixture
        .handle(&event(NativeEventAction::Update, "unrelated"))
        .await
        .is_err()
    );
    let next = fixture.issue_certificate();
    if recreate_before_bootstrap {
      fixture.secret(&next);
      assert!(
        fixture
          .handle(&event(NativeEventAction::Create, "origin"))
          .await
          .is_err()
      );
    }

    let routing = Resource {
      kind: crate::vars::RULE_KEY.to_owned(),
      created_at: Default::default(),
      spec: ResourceSpec {
        key: Default::default(),
        version: "v1".to_owned(),
        created_at: Default::default(),
        resource_key: "routing".to_owned(),
        data: json!(rule),
        metadata: None,
      },
    };
    fixture.reply("/resources", StatusCode::OK, json!([routing]));
    let recovery = reconcile(state, &fixture.pending).await;
    if recreate_before_bootstrap {
      recovery.unwrap();
    } else {
      // The secret lookup still returns 503. The observed deletion is enough
      // to disable this specific route even if other reconciliation needs retry.
      assert_closed(&fixture.site(), "/private");
      fixture.secret(&next);
      fixture
        .handle(&event(NativeEventAction::Create, "origin"))
        .await
        .unwrap();
    }
    assert_eq!(fixture.site(), saved);
    assert_eq!(fixture.active_cert(), next["Certificate"].as_str().unwrap());
  }
}

#[ntex::test]
async fn nested_secret_lifecycle_rejects_unusable_credentials() {
  let fixture = Fixture::new().await;
  let state = &fixture.state;
  let rule = declaration(Some("origin"));
  let mut first = fixture.issue_certificate();
  let trusted = Command::new("openssl")
    .current_dir(&fixture.directory.state_dir)
    .args([
      "x509",
      "-in",
      "fixture.crt",
      "-addtrust",
      "serverAuth",
      "-trustout",
    ])
    .output()
    .unwrap();
  assert!(trusted.status.success());
  first["Certificate"] = json!(String::from_utf8(trusted.stdout).unwrap());
  fixture.secret(&first);
  nginx::add_rule("routing", &rule, state).await.unwrap();
  assert_eq!(
    fixture.active_cert(),
    first["Certificate"].as_str().unwrap()
  );
  let valid = fixture.site();
  assert!(valid.contains("proxy_pass https://global.origin-8443-vm/;"));
  assert!(valid.contains("proxy_pass http://global.other-8080-vm/;"));
  let directives = valid.split_whitespace().collect::<Vec<_>>().join(" ");
  for (directive, suffix) in [
    ("proxy_ssl_certificate", "cert"),
    ("proxy_ssl_certificate_key", "key"),
  ] {
    let path = fixture
      .directory
      .state_dir
      .join(format!("secrets/origin.{suffix}"));
    assert!(directives.contains(&format!("{directive} {};", path.display())));
  }
  assert!(!valid.contains("proxy_ssl_verify"));
  assert!(!valid.contains("proxy_ssl_trusted_certificate"));

  let second = fixture.issue_certificate();
  let encrypted = openssl::pkey::PKey::private_key_from_pem(
    first["CertificateKey"].as_str().unwrap().as_bytes(),
  )
  .unwrap()
  .private_key_to_pem_pkcs8_passphrase(
    openssl::symm::Cipher::aes_256_cbc(),
    b"fixture",
  )
  .unwrap();
  for unusable in [
    json!({"Certificate": "invalid PEM", "CertificateKey": first["CertificateKey"]}),
    json!({"Certificate": first["Certificate"], "CertificateKey": "invalid key"}),
    json!({"Certificate": first["Certificate"], "CertificateKey": second["CertificateKey"]}),
    json!({"Certificate": first["Certificate"], "CertificateKey": String::from_utf8(encrypted).unwrap()}),
  ] {
    fixture.secret(&unusable);
    fixture
      .handle(&event(NativeEventAction::Update, "origin"))
      .await
      .unwrap();
    assert_closed(&fixture.site(), "/private");
    fixture.secret(&first);
    fixture
      .handle(&event(NativeEventAction::Update, "origin"))
      .await
      .unwrap();
    assert_eq!(fixture.site(), valid);
  }
  fixture.secret(&second);
  fixture
    .handle(&event(NativeEventAction::Update, "other-secret"))
    .await
    .unwrap();
  assert_eq!(
    fixture.active_cert(),
    first["Certificate"].as_str().unwrap()
  );
  fixture
    .handle(&event(NativeEventAction::Update, "origin"))
    .await
    .unwrap();
  assert_eq!(
    fixture.active_cert(),
    second["Certificate"].as_str().unwrap()
  );

  fixture.secret(&json!({"Certificate": 123}));
  fixture
    .handle(&event(NativeEventAction::Update, "origin"))
    .await
    .unwrap();
  assert_closed(&fixture.site(), "/private");
  fixture.secret(&first);
  fixture
    .handle(&event(NativeEventAction::Create, "origin"))
    .await
    .unwrap();
  assert_eq!(fixture.site(), valid);

  nginx::add_rule("routing", &declaration(None), state)
    .await
    .unwrap();
  assert!(
    fixture
      .site()
      .contains("proxy_pass http://global.origin-8443-vm/;")
  );
  nginx::add_rule("routing", &rule, state).await.unwrap();
  assert_eq!(fixture.site(), valid);

  fixture.reply(
    OTHER,
    StatusCode::SERVICE_UNAVAILABLE,
    json!({"msg": "retry"}),
  );
  fixture.reply(SECRET, StatusCode::NOT_FOUND, json!({"msg": "deleted"}));
  assert!(
    fixture
      .handle(&event(NativeEventAction::Destroy, "origin"))
      .await
      .is_err()
  );
  assert_closed(&fixture.site(), "/private");
  assert!(fixture.rebuild().await.is_err());
  assert_closed(&fixture.site(), "/private");
}

#[ntex::test]
async fn deleted_secret_with_rejected_listener_withdraws_only_affected_rule() {
  const SIBLING: &str = "/secrets/sibling/inspect";
  let fixture = Fixture::new().await;
  let state = &fixture.state;
  let certificate = fixture.issue_certificate();
  fixture.secret(&certificate);
  fixture.reply(SIBLING, StatusCode::OK, tls_secret("sibling", &certificate));
  let mut rule = json!(declaration(Some("origin")));
  rule["Rules"][0]["Network"] = json!("Public");
  rule["Rules"].as_array_mut().unwrap().push(json!({
    "Domain": "secure.routes.test", "Network": "Public", "Ssl": "origin",
    "Locations": [{"Path":"/", "Target":{"Url":"http://127.0.0.1:8002"}}]
  }));
  rule["Rules"].as_array_mut().unwrap().push(json!({
    "Domain": "sibling.routes.test", "Network": "Public", "Ssl": "sibling",
    "Locations": [{"Path":"/", "Target":{"Url":"http://127.0.0.1:8003"}}]
  }));
  let rule = serde_json::from_value(rule).unwrap();
  nginx::add_rule("routing", &rule, state).await.unwrap();
  let unaffected = serde_json::from_value(json!({"Rules":[{
    "Network":"Local", "Domain":"*.test", "Locations":[
      {"Path":"/", "Target":{"Url":"http://127.0.0.1:8001"}}
    ]
  }]}))
  .unwrap();
  nginx::add_rule("unaffected", &unaffected, state)
    .await
    .unwrap();
  let sites = fixture.directory.state_dir.join("sites-enabled");
  let other = fs::read(sites.join("unaffected.conf")).unwrap();
  // The key pair is usable, but nginx requires a client CA for VerifyClient.
  let mut invalid_listener = certificate.clone();
  invalid_listener["VerifyClient"] = json!(true);
  let info = fixture.daemon.lock().unwrap().replies["/info"].1.clone();
  for (rebuild, lose_listener) in
    [(false, false), (true, false), (false, true), (true, true)]
  {
    fixture.reply(SECRET, StatusCode::NOT_FOUND, json!({"msg":"deleted"}));
    fixture.reply(
      SIBLING,
      StatusCode::OK,
      tls_secret("sibling", &invalid_listener),
    );
    if lose_listener {
      fixture.reply(
        "/info",
        StatusCode::SERVICE_UNAVAILABLE,
        json!({"msg":"listener unavailable"}),
      );
    }
    let result = if rebuild {
      fixture.rebuild().await
    } else {
      fixture
        .handle(&event(NativeEventAction::Destroy, "origin"))
        .await
    };
    assert!(result.is_err());
    let denied = fixture.site();
    assert!(denied.contains("listen 127.0.0.1:80;"));
    assert!(denied.contains("server_name routes.test;"));
    assert!(denied.contains("listen 127.0.0.1:443 ssl;"));
    assert!(denied.contains("server_name secure.routes.test;"));
    assert!(denied.contains("ssl_reject_handshake on;"));
    assert!(denied.contains("return 503;"));
    assert!(!denied.contains("ssl_certificate"));
    assert!(!denied.contains("proxy_pass"));
    assert_eq!(fs::read(sites.join("unaffected.conf")).unwrap(), other);
    fixture.reply(SIBLING, StatusCode::OK, tls_secret("sibling", &certificate));
    fixture.reply("/info", StatusCode::OK, info.clone());
    // Keep the validated deny-only listeners while the secret cannot be read.
    fixture.reply(
      SECRET,
      StatusCode::SERVICE_UNAVAILABLE,
      json!({"msg":"retry"}),
    );
    assert!(
      fixture
        .handle(&event(NativeEventAction::Update, "origin"))
        .await
        .is_err()
    );
    if rebuild {
      assert!(fixture.rebuild().await.is_err());
    }
    assert_eq!(fixture.site(), denied);
    fixture.secret(&certificate);
    fixture
      .handle(&event(NativeEventAction::Create, "origin"))
      .await
      .unwrap();
    assert!(
      fixture
        .site()
        .contains("proxy_pass https://global.origin-8443-vm/;")
    );
  }
}

#[ntex::test]
async fn upgrade_does_not_retain_unverified_legacy_site_on_tls_lookup_failure()
{
  let fixture = Fixture::new().await;
  let state = &fixture.state;
  let rule = declaration(Some("origin"));
  fixture.secret(&fixture.issue_certificate());
  nginx::add_rule("routing", &rule, state).await.unwrap();
  let generated = fixture.site();
  // Model an existing site from a controller predating TLS-intent metadata.
  let (_, old_format) = generated.split_once("# ncproxy-upstreams: ").unwrap();
  let old_site = format!("# ncproxy-upstreams: {old_format}").replace(
    "proxy_pass https://global.origin-8443-vm",
    "proxy_pass http://global.origin-8443-vm",
  );
  assert!(old_site.contains("proxy_pass http://global.origin-8443-vm"));
  fixture.reply(
    SECRET,
    StatusCode::SERVICE_UNAVAILABLE,
    json!({"msg":"retry"}),
  );
  for rebuild in [false, true] {
    fs::write(
      fixture
        .directory
        .state_dir
        .join("sites-enabled/routing.conf"),
      &old_site,
    )
    .unwrap();
    let result = if rebuild {
      fixture.rebuild().await
    } else {
      resource::refresh_rule("routing", state).await
    };
    assert!(result.is_err());
    let denied = fixture.site();
    assert!(!denied.contains("proxy_pass http://global.origin-8443-vm"));
    assert!(denied.contains("server_name routes.test;"));
    assert!(denied.contains("return 503;"));
  }
}

#[ntex::test]
async fn accepted_rule_without_files_serves_resolved_paths_during_a_retry() {
  for rebuild in [false, true] {
    let fixture = Fixture::new().await;
    let state = &fixture.state;
    let rule = declaration(Some("origin"));
    fixture.reply(
      SECRET,
      StatusCode::SERVICE_UNAVAILABLE,
      json!({"msg": "retry"}),
    );
    assert!(nginx::add_rule("routing", &rule, state).await.is_err());
    assert!(state.accepted_rules.lock().await.get("routing").is_none());
    assert!(!state.store.has_rule("routing").await.unwrap());

    // Simulate the first publication of an already accepted declaration.
    state
      .accepted_rules
      .lock()
      .await
      .apply("routing".into(), rule);
    let result = if rebuild {
      fixture.rebuild().await
    } else {
      fixture
        .handle(&event(NativeEventAction::Update, "origin"))
        .await
    };
    assert!(result.is_err());
    let partial = fixture.site();
    assert_closed(&partial, "/private");
    assert!(partial.contains("proxy_pass http://global.other-8080-vm/;"));

    fixture.secret(&fixture.issue_certificate());
    reconcile(state, &fixture.pending).await.unwrap();
    assert!(
      fixture
        .site()
        .contains("proxy_pass https://global.origin-8443-vm/;")
    );
  }
}

#[ntex::test]
async fn transient_refresh_recovers_while_nginx_rejects_another_listener() {
  const BROKEN: &str = "/secrets/broken/inspect";
  let fixture = Fixture::new().await;
  let state = &fixture.state;
  let rule = declaration(Some("origin"));
  let first = fixture.issue_certificate();
  fixture.secret(&first);
  nginx::add_rule("routing", &rule, state).await.unwrap();
  let valid = fixture.site();
  let second = fixture.issue_certificate();
  fixture.reply(BROKEN, StatusCode::OK, tls_secret("broken", &first));
  let independent = serde_json::from_value(json!({"Rules":[{
    "Network":"Local", "Domain":"independent.test", "Ssl":"broken",
    "Locations":[{"Path":"/", "Target":{"Url":"http://127.0.0.1:8002"}}]
  }]}))
  .unwrap();
  nginx::add_rule("independent", &independent, state)
    .await
    .unwrap();
  let separate_site = fixture
    .directory
    .state_dir
    .join("sites-enabled/independent.conf");
  let old_site = fs::read(&separate_site).unwrap();
  let (sender, events) = mpsc::unbounded();
  for key in ["broken", "origin"] {
    sender
      .unbounded_send(Ok::<_, IoError>(event(NativeEventAction::Update, key)))
      .unwrap();
  }
  let refresh = async |event: Event| {
    if event.actor.as_ref().unwrap().key.as_deref() == Some("broken") {
      // Test nginx's own rollback, including bytes for a rotated, valid pair.
      let mut rejected = second.clone();
      rejected["VerifyClient"] = json!(true);
      fixture.reply(BROKEN, StatusCode::OK, tls_secret("broken", &rejected));
      let result = fixture.handle(&event).await;
      assert!(result.is_err());
      return result;
    }
    fixture.reply(
      SECRET,
      StatusCode::SERVICE_UNAVAILABLE,
      json!({"msg": "retry"}),
    );
    let result = fixture.handle(&event).await;
    assert!(result.is_err());
    assert_eq!(fixture.site(), valid);
    assert_eq!(
      fixture.active_cert(),
      first["Certificate"].as_str().unwrap()
    );
    fixture.secret(&second);
    result
  };
  let recover = || async {
    let result = reconcile(state, &fixture.pending).await;
    if fixture.active_cert() == second["Certificate"].as_str().unwrap() {
      assert!(result.is_err(), "the broken dependency still needs a retry");
      sender.close_channel();
    }
    result
  };
  ntex::time::timeout(
    Duration::from_secs(8),
    consume_events(
      events,
      refresh,
      recover,
      || futures::future::ready(Ok(None)),
      Duration::from_millis(5),
      Duration::from_millis(10),
      INVENTORY_INTERVAL,
    ),
  )
  .await
  .unwrap();
  assert_eq!(fs::read(separate_site).unwrap(), old_site);
  for (field, suffix) in [("Certificate", "cert"), ("CertificateKey", "key")] {
    let path = fixture
      .directory
      .state_dir
      .join(format!("secrets/broken.{suffix}"));
    assert_eq!(
      fs::read_to_string(path).unwrap(),
      first[field].as_str().unwrap()
    );
  }
  assert_eq!(
    fixture.active_cert(),
    second["Certificate"].as_str().unwrap()
  );
}

#[ntex::test]
async fn absent_proposal_is_fenced_only_by_deleting_its_own_name() {
  let fixture = Fixture::new().await;
  let state = &fixture.state;
  fixture.secret(&fixture.issue_certificate());
  let rule = declaration(Some("origin"));
  nginx::add_rule("unrelated", &declaration(None), state)
    .await
    .unwrap();
  for removed in ["routing", "unrelated"] {
    let (captured, release) = fixture.pause_secret();
    let delete = async {
      captured.await.unwrap();
      nginx::del_rule(removed, state).await.unwrap();
      release.send(()).unwrap();
    };
    let (proposal, ()) = ntex::time::timeout(
      Duration::from_secs(8),
      futures::future::join(nginx::add_rule("routing", &rule, state), delete),
    )
    .await
    .unwrap();
    let expected = removed != "routing";
    assert_eq!(proposal.is_ok(), expected);
    assert_eq!(state.store.has_rule("routing").await.unwrap(), expected);
    assert_eq!(
      state.accepted_rules.lock().await.get("routing").is_some(),
      expected
    );
  }
  assert!(
    fixture
      .site()
      .contains("proxy_pass https://global.origin-8443-vm/;")
  );
}

#[ntex::test]
async fn sustained_dependency_churn_interrupts_a_put_without_publishing() {
  let fixture = Fixture::new().await;
  let state = &fixture.state;
  fixture.secret(&fixture.issue_certificate());
  let rule = declaration(Some("origin"));
  let mut pause = Some(fixture.pause_secret());
  let churn = async {
    for attempt in 1..=3 {
      let (captured, release) = pause.take().unwrap();
      captured.await.unwrap();
      fixture
        .handle(&event(NativeEventAction::Update, "unrelated"))
        .await
        .unwrap();
      if attempt < 3 {
        pause = Some(fixture.pause_secret());
      }
      release.send(()).unwrap();
    }
  };
  let (proposal, ()) = ntex::time::timeout(
    Duration::from_secs(8),
    futures::future::join(nginx::add_rule("routing", &rule, state), churn),
  )
  .await
  .unwrap();
  assert_eq!(
    proposal.unwrap_err().into_inner().kind(),
    std::io::ErrorKind::Interrupted
  );
  assert!(!state.store.has_rule("routing").await.unwrap());
  assert!(state.accepted_rules.lock().await.get("routing").is_none());
  nginx::add_rule("routing", &rule, state).await.unwrap();
  assert!(
    fixture
      .site()
      .contains("proxy_pass https://global.origin-8443-vm/;")
  );
}

#[ntex::test]
async fn declaration_churn_leaves_an_interrupted_refresh_pending() {
  let fixture = Fixture::new().await;
  let state = &fixture.state;
  let original = fixture.issue_certificate();
  fixture.secret(&original);
  nginx::add_rule("routing", &declaration(Some("origin")), state)
    .await
    .unwrap();
  let rotated = fixture.issue_certificate();
  fixture.secret(&rotated);

  let mut pause = Some(fixture.pause_secret());
  let churn = async {
    for attempt in 1..=3 {
      let (captured, release) = pause.take().unwrap();
      captured.await.unwrap();
      let sibling = serde_json::from_value(json!({"Rules": [{
        "Network": "Local", "Domain": "sibling.test",
        "Locations": [{"Path": "/", "Target": {"Url": format!("http://127.0.0.1:810{attempt}")}}]
      }]})).unwrap();
      {
        let _guard = state.config_lock.lock().await;
        state
          .accepted_rules
          .lock()
          .await
          .apply("sibling".into(), sibling);
      }
      if attempt < 3 {
        pause = Some(fixture.pause_secret());
      }
      release.send(()).unwrap();
    }
  };
  let update = event(NativeEventAction::Update, "origin");
  let (refresh, ()) = ntex::time::timeout(
    Duration::from_secs(8),
    futures::future::join(fixture.handle(&update), churn),
  )
  .await
  .unwrap();
  assert_eq!(
    refresh.unwrap_err().into_inner().kind(),
    std::io::ErrorKind::Interrupted
  );
  assert!(fixture.pending.borrow().contains("routing"));
  assert_eq!(
    fixture.active_cert(),
    original["Certificate"].as_str().unwrap()
  );
  reconcile(state, &fixture.pending).await.unwrap();
  assert!(fixture.pending.borrow().is_empty());
  assert_eq!(
    fixture.active_cert(),
    rotated["Certificate"].as_str().unwrap()
  );
}

#[ntex::test]
async fn inventory_recovers_a_missed_rotation_during_rule_preparation() {
  let fixture = Fixture::new().await;
  let state = &fixture.state;
  let rule = declaration(Some("origin"));
  fixture.secret(&fixture.issue_certificate());
  nginx::add_rule("routing", &rule, state).await.unwrap();

  // Hold a PUT after it reads the old credentials. Only the inventory
  // rebuild learns about the rotation, never the live Secret handler.
  let (captured, release) = fixture.pause_secret();
  let next = fixture.issue_certificate();
  let recover = async {
    captured.await.unwrap();
    fixture.secret(&next);
    reconcile(state, &fixture.pending).await.unwrap();
    assert_eq!(fixture.active_cert(), next["Certificate"].as_str().unwrap());
    release.send(()).unwrap();
  };
  let (proposal, ()) = ntex::time::timeout(
    Duration::from_secs(8),
    futures::future::join(nginx::add_rule("routing", &rule, state), recover),
  )
  .await
  .unwrap();
  proposal.unwrap();
  assert_eq!(fixture.active_cert(), next["Certificate"].as_str().unwrap());
}

#[ntex::test]
async fn inventory_rechecks_a_missed_recreation_after_a_failed_destroy() {
  let fixture = Fixture::new().await;
  let state = &fixture.state;
  fixture.secret(&fixture.issue_certificate());
  nginx::add_rule("routing", &declaration(Some("origin")), state)
    .await
    .unwrap();
  let valid = fixture.site();
  let sibling = fixture.daemon.lock().unwrap().replies[OTHER].1.clone();
  fixture.reply(
    OTHER,
    StatusCode::SERVICE_UNAVAILABLE,
    json!({"msg":"retry"}),
  );
  fixture.reply(SECRET, StatusCode::NOT_FOUND, json!({"msg":"deleted"}));
  assert!(
    fixture
      .handle(&event(NativeEventAction::Destroy, "origin"))
      .await
      .is_err()
  );
  assert_closed(&fixture.site(), "/private");

  let next = fixture.issue_certificate();
  fixture.secret(&next);
  fixture.reply(OTHER, StatusCode::OK, sibling);
  reconcile(state, &fixture.pending).await.unwrap();
  assert_eq!(fixture.site(), valid);
  assert_eq!(fixture.active_cert(), next["Certificate"].as_str().unwrap());
}

#[ntex::test]
async fn stale_preparation_cannot_restore_previous_secret_or_removed_rule() {
  let fixture = Fixture::new().await;
  let state = &fixture.state;
  let rule = declaration(Some("origin"));
  fixture.secret(&fixture.issue_certificate());
  nginx::add_rule("routing", &rule, state).await.unwrap();
  for remove in [false, true] {
    let generation = state.accepted_rules.lock().await.generation;
    let (captured, release) = fixture.pause_secret();
    let old = async {
      if remove {
        assert!(nginx::add_rule("routing", &rule, state).await.is_err());
      } else {
        assert!(
          !nginx::add_rule_if_current("routing", &rule, generation, state)
            .await
            .unwrap()
        );
      }
    };
    let next = async {
      captured.await.unwrap();
      if remove {
        nginx::del_rule("routing", state).await.unwrap();
      } else {
        let second = fixture.issue_certificate();
        fixture.secret(&second);
        fixture
          .handle(&event(NativeEventAction::Update, "origin"))
          .await
          .unwrap();
      }
      let current = fixture.active_cert();
      release.send(()).unwrap();
      current
    };
    let ((), current) = ntex::time::timeout(
      Duration::from_secs(8),
      futures::future::join(old, next),
    )
    .await
    .unwrap();
    assert_eq!(fixture.active_cert(), current);
    assert_eq!(
      fixture
        .directory
        .state_dir
        .join("sites-enabled/routing.conf")
        .exists(),
      !remove
    );
  }
}

#[ntex::test]
async fn rejected_replacement_is_never_replayed() {
  let fixture = Fixture::new().await;
  let state = &fixture.state;
  let plain = declaration(None);
  nginx::add_rule("routing", &plain, state).await.unwrap();
  let valid = fixture.site();
  assert!(valid.contains("proxy_pass http://global.origin-8443-vm/;"));
  let proposal = declaration(Some("origin"));
  assert!(nginx::add_rule("routing", &proposal, state).await.is_err());
  assert_eq!(fixture.site(), valid);
  fixture
    .secret(&json!({"Certificate": "unusable", "CertificateKey": "unusable"}));
  assert!(nginx::add_rule("routing", &proposal, state).await.is_err());
  assert_eq!(
    json!(state.accepted_rules.lock().await.get("routing")),
    json!(plain)
  );
  assert_eq!(fixture.site(), valid);
  fixture.secret(&fixture.issue_certificate());
  fixture.rebuild().await.unwrap();
  assert_eq!(fixture.site(), valid);
}

#[ntex::test]
async fn rejected_listener_cannot_restore_an_omitted_workload() {
  let fixture = Fixture::new().await;
  let certificate = fixture.issue_certificate();
  fixture.secret(&certificate);
  let mut rule = json!(declaration(None));
  rule["Rules"].as_array_mut().unwrap().push(json!({
    "Network": "Local", "Domain": "client-auth.test", "Ssl": "origin",
    "Locations": [{"Path": "/", "Target": {"Url": "http://127.0.0.1:8004"}}]
  }));
  let rule = serde_json::from_value(rule).unwrap();
  nginx::add_rule("routing", &rule, &fixture.state)
    .await
    .unwrap();
  let running = fixture.daemon.lock().unwrap().replies[ORIGIN].1.clone();
  let mut stopped = running.clone();
  stopped["Instances"][0]["Data"]["State"]["Status"] = json!("exited");
  let mut rejected = certificate.clone();
  rejected["VerifyClient"] = json!(true);
  let update = event(NativeEventAction::Update, "origin");
  for (rebuild, vm) in [(false, stopped), (true, json!(VmInspect::default()))] {
    assert!(
      fixture
        .site()
        .contains("proxy_pass http://global.origin-8443-vm/;")
    );
    fixture.reply(ORIGIN, StatusCode::OK, vm);
    fixture.secret(&rejected);
    let result = if rebuild {
      fixture.rebuild().await
    } else {
      fixture.handle(&update).await
    };
    assert!(result.is_err());
    let denied = fixture.site();
    assert!(denied.contains("server_name routes.test;"));
    assert!(denied.contains("return 503;"));
    assert!(!denied.contains("proxy_pass"));
    // The next valid candidate can publish its healthy siblings immediately.
    fixture.secret(&certificate);
    fixture.handle(&update).await.unwrap();
    let partial = fixture.site();
    assert!(!partial.contains("global.origin-8443-vm"));
    assert!(partial.contains("proxy_pass http://global.other-8080-vm/;"));
    fixture.reply(ORIGIN, StatusCode::OK, running.clone());
    fixture.rebuild().await.unwrap();
  }
}

#[ntex::test]
async fn stopped_or_empty_workloads_expire_even_with_an_unavailable_sibling() {
  let fixture = Fixture::new().await;
  let state = &fixture.state;
  let plain = declaration(None);
  nginx::add_rule("routing", &plain, state).await.unwrap();
  let origin = fixture.daemon.lock().unwrap().replies[ORIGIN].1.clone();
  let other = fixture.daemon.lock().unwrap().replies[OTHER].1.clone();
  let mut stopped = origin.clone();
  stopped["Instances"][0]["Data"]["State"]["Status"] = json!("exited");
  for (rebuild, vm) in [(false, stopped), (true, json!(VmInspect::default()))] {
    assert!(
      fixture
        .site()
        .contains("proxy_pass http://global.origin-8443-vm/;")
    );
    fixture.reply(ORIGIN, StatusCode::OK, vm);
    fixture.reply(
      OTHER,
      StatusCode::SERVICE_UNAVAILABLE,
      json!({"msg":"unavailable"}),
    );
    let result = if rebuild {
      fixture.rebuild().await
    } else {
      // The rule callback has succeeded but the daemon has not published a
      // Resource. This event must still find its consumer in the accepted rules.
      let mut stop = event(NativeEventAction::Stop, "global.origin");
      let actor = stop.actor.as_mut().unwrap();
      actor.kind = EventActorKind::Vm;
      actor.attributes = Some(json!({"Name":"origin", "Namespace":"global"}));
      fixture.handle(&stop).await
    };
    assert!(result.is_err());
    let site = fixture.site();
    assert!(!site.contains("global.origin-8443-vm"));
    assert_closed(&site, "/other");
    // The omission alone completes without retrying when the sibling returns.
    fixture.reply(OTHER, StatusCode::OK, other.clone());
    fixture.rebuild().await.unwrap();
    let site = fixture.site();
    assert!(!site.contains("global.origin-8443-vm"));
    assert!(site.contains("proxy_pass http://global.other-8080-vm/;"));
    fixture.reply(ORIGIN, StatusCode::OK, origin.clone());
    fixture.rebuild().await.unwrap();
  }
}

#[ntex::test]
async fn bulk_rollback_recovers_fresh_and_legacy_routes_without_an_event() {
  for legacy_site in [false, true] {
    let fixture = Fixture::new().await;
    let state = &fixture.state;
    let first = fixture.issue_certificate();
    fixture.secret(&first);
    let healthy = declaration(Some("origin"));
    let sites = fixture.directory.state_dir.join("sites-enabled");
    if legacy_site {
      nginx::add_rule("routing", &healthy, state).await.unwrap();
      let site = fixture.site();
      // Prior versions could emit HTTP despite the accepted TLS declaration.
      let (_, before_marker) =
        site.split_once("# ncproxy-upstreams: ").unwrap();
      let legacy = format!("# ncproxy-upstreams: {before_marker}").replace(
        "https://global.origin-8443-vm",
        "http://global.origin-8443-vm",
      );
      fs::write(sites.join("routing.conf"), legacy).unwrap();
    } else {
      state
        .accepted_rules
        .lock()
        .await
        .apply("routing".into(), healthy);
      assert!(!sites.join("routing.conf").exists());
    }

    // Both keys decode, but nginx requires a client CA for this directive.
    // This accepted rule keeps the inventory transaction from committing.
    let mut broken = first.clone();
    broken["VerifyClient"] = json!(true);
    fixture.reply(
      "/secrets/broken/inspect",
      StatusCode::OK,
      tls_secret("broken", &broken),
    );
    let invalid = serde_json::from_value(json!({"Rules":[{
      "Domain":"invalid.test", "Network":"Local", "Ssl":"broken",
      "Locations":[{"Path":"/", "Target":{"Url":"http://127.0.0.1:8002"}}]
    }]}))
    .unwrap();
    state
      .accepted_rules
      .lock()
      .await
      .apply("invalid".into(), invalid);
    assert!(fixture.pending.borrow().is_empty());

    assert!(reconcile(state, &fixture.pending).await.is_err());
    let serving = fixture.site();
    assert!(serving.contains("proxy_pass https://global.origin-8443-vm/;"));
    assert!(!serving.contains("proxy_pass http://global.origin-8443-vm/;"));
    assert_eq!(
      fixture.active_cert(),
      first["Certificate"].as_str().unwrap()
    );
    assert!(!sites.join("invalid.conf").exists());
    assert_eq!(
      *fixture.pending.borrow(),
      BTreeSet::from(["invalid".into()])
    );
  }
}
