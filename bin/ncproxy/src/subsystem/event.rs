use std::{
  cell::RefCell, collections::BTreeSet, future::Future, str::FromStr,
  sync::Arc, time::Duration,
};

use futures::{
  Stream, StreamExt,
  future::{Either, LocalBoxFuture, select},
  stream::FuturesUnordered,
};
use ntex::{rt, time::timeout};

use nanocl_error::io::{IoError, IoResult};

use nanocl_utils::versioning;
use nanocld_client::{
  NanocldClient,
  stubs::{
    proxy::ResourceProxyRule,
    resource_kind::{ResourceKindPartial, ResourceKindSpec},
    system::Event,
    system::{EventActorKind, EventKind, NativeEventAction},
  },
};

use crate::{models::SystemStateRef, utils, vars};

const RETRY_DELAY: Duration = Duration::from_secs(2);
const MAX_RECOVERY_RETRY_DELAY: Duration = Duration::from_secs(30);
const INVENTORY_INTERVAL: Duration = Duration::from_secs(300);
const HISTORY_TIMEOUT: Duration = Duration::from_secs(1);

fn cargo_has_committed_start(
  cargo: &nanocld_client::stubs::cargo::CargoInspect,
) -> bool {
  cargo.status.actual == nanocld_client::stubs::system::ObjPsStatusKind::Start
}

fn cargo_event_refreshes_route(
  cargo: &nanocld_client::stubs::cargo::CargoInspect,
  action: &NativeEventAction,
) -> bool {
  if !cargo_has_committed_start(cargo) {
    return false;
  }
  // Preserve nightly's single handoff: healthless/NONE Cargoes refresh on
  // Start, while a health-gated Cargo refreshes on the following Healthy.
  // Nanocld commits aggregate health and actual state before either event.
  let healthchecked = cargo.status.health
    == nanocld_client::stubs::system::ObjPsHealthStatusKind::Healthy;
  match action {
    NativeEventAction::Start => !healthchecked,
    NativeEventAction::Healthy => healthchecked,
    _ => false,
  }
}

async fn cargo_event_should_refresh_route(
  name: &str,
  namespace: &str,
  action: &NativeEventAction,
  state: &SystemStateRef,
  pending: &RefCell<BTreeSet<String>>,
) -> IoResult<bool> {
  let key =
    nanocld_client::stubs::resource_key::ResourceKey::new(name, namespace)
      .map_err(|err| IoError::invalid_input("Cargo key", &err.to_string()))?;
  let cargo = match state.client.inspect_cargo(key.as_str()).await {
    Ok(cargo) => cargo,
    Err(err) => {
      // This readiness lookup precedes the ordinary rule refresh.
      let target = format!("{key}.c");
      let names = consumer_names(state, |rule| {
        utils::resource::targets_workload(rule, &target)
      })
      .await;
      pending.borrow_mut().extend(names);
      return Err(err.into());
    }
  };
  Ok(cargo_event_refreshes_route(&cargo, action))
}

/// Get workload name and namespace attributes from a nanocld event.
fn get_workload_attributes(
  attributes: &Option<serde_json::Value>,
) -> IoResult<(String, String)> {
  let attributes = attributes.clone().unwrap_or_default();
  let name = attributes
    .get("Name")
    .map(|e| e.as_str().unwrap_or_default().to_owned())
    .ok_or_else(|| IoError::invalid_data("Attribute Name", "Missing value"))?;
  let namespace_name = attributes
    .get("Namespace")
    .map(|e| e.as_str().unwrap_or_default().to_owned())
    .ok_or_else(|| {
      IoError::invalid_data("Attribute Namespace", "Missing value")
    })?;
  Ok((name, namespace_name))
}

/// Fence preparations that started before the event. Configuration publication
/// and dependency observation share this lock, including rule callbacks.
async fn observe_dependency(state: &SystemStateRef) {
  let _guard = state.config_lock.lock().await;
  state.accepted_rules.lock().await.dependency_changed();
}

async fn update_workload_rules(
  name: &str,
  namespace: &str,
  kind: &str,
  state: &SystemStateRef,
  pending: &RefCell<BTreeSet<String>>,
) -> IoResult<()> {
  let key = utils::resource::workload_target_key(name, namespace, kind)?;
  refresh_consumers(
    |rule| utils::resource::targets_workload(rule, &key),
    state,
    pending,
  )
  .await
}

async fn refresh_consumers(
  matches: impl Fn(&ResourceProxyRule) -> bool,
  state: &SystemStateRef,
  pending: &RefCell<BTreeSet<String>>,
) -> IoResult<()> {
  // Callbacks can have accepted rules even while the initial inventory is
  // unavailable. Reconcile those consumers and retry the inventory separately.
  let inventory = utils::resource::initialize_rules(state).await;
  let consumers = consumer_names(state, matches).await;
  refresh_rules(consumers, state, pending).await?;
  inventory
}

async fn consumer_names(
  state: &SystemStateRef,
  matches: impl Fn(&ResourceProxyRule) -> bool,
) -> Vec<String> {
  state
    .accepted_rules
    .lock()
    .await
    .iter()
    .filter(|(_, rule)| matches(rule))
    .map(|(name, _)| name.clone())
    .collect()
}

async fn refresh_rules(
  names: impl IntoIterator<Item = String>,
  state: &SystemStateRef,
  pending: &RefCell<BTreeSet<String>>,
) -> IoResult<()> {
  let mut updates = names
    .into_iter()
    .map(|name| async move {
      let result = utils::resource::refresh_rule(&name, state).await;
      (name, result)
    })
    .collect::<FuturesUnordered<_>>();
  let mut result = Ok(());
  while let Some((name, update)) = updates.next().await {
    match update {
      Ok(()) => {
        pending.borrow_mut().remove(&name);
      }
      Err(err) => {
        pending.borrow_mut().insert(name);
        result = Err(err);
      }
    }
  }
  result
}

async fn reconcile(
  state: &SystemStateRef,
  pending: &RefCell<BTreeSet<String>>,
) -> IoResult<()> {
  let mut names = pending.take();
  let result = utils::resource::rebuild_all_rules(state, &mut names).await;
  // Include changes rolled back by nginx, even at startup before any event.
  // Each retry resolves the current accepted declaration and dependencies.
  if result.is_err()
    && let Err(err) = refresh_rules(names, state, pending).await
  {
    log::warn!("event::loop: rule refresh failed: {err}");
  }
  result
}

/// Analyze nanocld events and update nginx configuration
async fn on_event(
  event: &Event,
  state: &SystemStateRef,
  pending: &RefCell<BTreeSet<String>>,
) -> IoResult<()> {
  let action = NativeEventAction::from_str(&event.action)?;
  let kind = &event.kind;
  let Some(actor) = event.actor.clone() else {
    return Ok(());
  };
  let actor_kind = &actor.kind;
  log::trace!("event::on_event: {kind} {action} {actor_kind}");
  match (actor_kind, action) {
    (EventActorKind::Cargo, action @ NativeEventAction::Start)
    | (EventActorKind::Cargo, action @ NativeEventAction::Healthy) => {
      observe_dependency(state).await;
      let (name, namespace) = get_workload_attributes(&actor.attributes)?;
      if cargo_event_should_refresh_route(
        &name, &namespace, &action, state, pending,
      )
      .await?
      {
        update_workload_rules(&name, &namespace, "c", state, pending).await?;
      }
      Ok(())
    }
    (EventActorKind::Cargo, NativeEventAction::Update) => {
      // Start/Healthy already performed the route handoff. Update is the
      // terminal rollout-completion signal for command and API waiters, so it
      // must not trigger a second reload.
      Ok(())
    }
    (EventActorKind::Cargo, NativeEventAction::Unhealthy)
    | (EventActorKind::Cargo, NativeEventAction::Stop)
    | (EventActorKind::Cargo, NativeEventAction::Destroy) => {
      observe_dependency(state).await;
      let (name, namespace) = get_workload_attributes(&actor.attributes)?;
      update_workload_rules(&name, &namespace, "c", state, pending).await
    }
    (EventActorKind::Vm, NativeEventAction::Start)
    | (EventActorKind::Vm, NativeEventAction::Update)
    | (EventActorKind::Vm, NativeEventAction::Stop)
    | (EventActorKind::Vm, NativeEventAction::Destroy) => {
      observe_dependency(state).await;
      let (name, namespace) = get_workload_attributes(&actor.attributes)?;
      update_workload_rules(&name, &namespace, "v", state, pending).await
    }
    (
      EventActorKind::Secret,
      action @ (NativeEventAction::Create
      | NativeEventAction::Update
      | NativeEventAction::Destroy),
    ) if event.kind == EventKind::Normal => {
      let Some(secret) = actor.key.as_deref() else {
        return Ok(());
      };
      let destroyed = action == NativeEventAction::Destroy;
      let epoch = {
        let _guard = state.config_lock.lock().await;
        let mut accepted = state.accepted_rules.lock().await;
        accepted.dependency_changed();
        if destroyed {
          accepted.pending_secret_deletions.insert(secret.to_owned());
        } else {
          accepted.pending_secret_deletions.remove(secret);
        }
        accepted.dependency_epoch
      };
      refresh_consumers(
        |rule| utils::resource::tls_secrets(rule).any(|name| name == secret),
        state,
        pending,
      )
      .await?;
      if destroyed {
        let mut accepted = state.accepted_rules.lock().await;
        if accepted.dependency_epoch == epoch {
          accepted.pending_secret_deletions.remove(secret);
        }
      }
      Ok(())
    }
    _ => Ok(()),
  }
}

pub(super) async fn ensure_self_config(client: &NanocldClient) -> IoResult<()> {
  let formatted_version = versioning::format_version(vars::VERSION);
  let resource_kind = ResourceKindPartial {
    name: "ncproxy.io/rule".to_owned(),
    version: format!("v{formatted_version}"),
    metadata: None,
    data: ResourceKindSpec {
      schema: None,
      url: Some("unix:///run/nanocl/proxy.sock".to_owned()),
    },
  };
  if client
    .inspect_resource_kind_version(&resource_kind.name, &resource_kind.version)
    .await
    .is_ok()
  {
    return Ok(());
  }
  client.create_resource_kind(&resource_kind).await?;
  Ok(())
}

/// Ordinary refresh failures arm the same backoff timer as failed inventory
/// recovery. Further events cannot postpone an already scheduled retry.
/// Await each handler and recovery serially: event-driven route refreshes must
/// finish before another recovery resolves or commits its configuration.
async fn consume_events<S, E, H, HF, R, RF, LF>(
  mut stream: S,
  mut handle: H,
  mut recover: R,
  mut latest: impl FnMut() -> LF,
  retry_delay: Duration,
  max_retry_delay: Duration,
  inventory_interval: Duration,
) where
  S: Stream<Item = Result<Event, E>> + Unpin,
  E: std::fmt::Display,
  H: FnMut(Event) -> HF,
  HF: Future<Output = IoResult<()>>,
  R: FnMut() -> RF,
  RF: Future<Output = IoResult<()>>,
  LF: Future<Output = IoResult<Option<Event>>>,
{
  let mut retry: LocalBoxFuture<'static, ()> = Box::pin(async {});
  let mut retry_scheduled = true;
  let mut last_seen = None;
  let mut next_delay = retry_delay;
  loop {
    // Poll the retained timer first so a busy event stream cannot postpone it.
    let marker = match select(&mut retry, stream.next()).await {
      // Read before rebuilding so a concurrent change remains observable.
      // Only the read has this deadline. Let the rebuild finish before
      // handling queued events to avoid interrupting an nginx reload.
      Either::Left(_) => match timeout(HISTORY_TIMEOUT, latest()).await {
        Ok(Ok(event)) => {
          let key = event.map(|event| event.key);
          if !retry_scheduled && (key.is_none() || key == last_seen) {
            retry = Box::pin(ntex::time::sleep(inventory_interval));
            continue;
          }
          key
        }
        Ok(Err(err)) => {
          log::warn!("event::loop: inventory lookup failed: {err}");
          last_seen
        }
        Err(()) => {
          log::warn!("event::loop: inventory lookup timed out");
          last_seen
        }
      },
      Either::Right((Some(Ok(event)), _))
        if event.is_process_inventory_sync() =>
      {
        if !retry_scheduled && last_seen == Some(event.key) {
          continue;
        }
        Some(event.key)
      }
      Either::Right((Some(Ok(event)), _)) => {
        if let Err(err) = handle(event).await {
          log::warn!("event::loop: {err}");
          if !retry_scheduled {
            retry = Box::pin(ntex::time::sleep(retry_delay));
            retry_scheduled = true;
            next_delay = retry_delay.saturating_mul(2).min(max_retry_delay);
          }
        }
        continue;
      }
      Either::Right((Some(Err(err)), _)) => {
        log::warn!("event::loop: {err}");
        break;
      }
      Either::Right((None, _)) => break,
    };
    match recover().await {
      Ok(()) => {
        last_seen = marker;
        retry = Box::pin(ntex::time::sleep(inventory_interval));
        retry_scheduled = false;
        next_delay = retry_delay;
      }
      Err(err) => {
        log::warn!(
          "event::loop: reconciliation failed: {err}; retrying in {} seconds",
          next_delay.as_secs()
        );
        retry = Box::pin(ntex::time::sleep(next_delay));
        retry_scheduled = true;
        next_delay = next_delay.saturating_mul(2).min(max_retry_delay);
      }
    }
  }
}

async fn r#loop(state: &SystemStateRef) {
  let pending = RefCell::new(BTreeSet::new());
  loop {
    log::info!("event::loop: subscribing to nanocld events");
    match state.client.watch_events(None).await {
      Err(err) => {
        log::warn!("event::loop: {err}");
      }
      Ok(stream) => {
        if let Err(err) = ensure_self_config(&state.client).await {
          log::warn!("event::loop: {err}");
          ntex::time::sleep(RETRY_DELAY).await;
          continue;
        }
        // Initialization owns the base config; reconnecting must not replace
        // its health generation without an nginx reload.
        log::info!("event::loop: subscribed to nanocld events");
        let pending = &pending;
        consume_events(
          stream,
          |event| async move { on_event(&event, state, pending).await },
          || reconcile(state, pending),
          || async {
            state
              .client
              .latest_process_inventory_sync()
              .await
              .map_err(Into::into)
          },
          RETRY_DELAY,
          MAX_RECOVERY_RETRY_DELAY,
          INVENTORY_INTERVAL,
        )
        .await;
      }
    }
    log::warn!("event::loop: retrying in 2 seconds");
    ntex::time::sleep(RETRY_DELAY).await;
  }
}

/// Spawn new thread with event loop to watch for nanocld events
pub(crate) fn spawn(state: &SystemStateRef) {
  let event_state = Arc::clone(state);
  rt::Arbiter::new().handle().spawn(async move {
    rt::spawn(async move {
      r#loop(&event_state).await;
      rt::Arbiter::current().stop();
    });
  });
}

#[cfg(test)]
mod tls_reconciliation;

#[cfg(test)]
mod tests {
  use nanocld_client::stubs::{
    cargo::CargoInspect,
    system::{EventKind, ObjPsHealthStatusKind, ObjPsStatusKind},
  };

  use super::*;

  fn state_sync_event() -> Event {
    serde_json::from_value(serde_json::json!({
      "Key": "00000000-0000-0000-0000-000000000000",
      "CreatedAt": "2026-01-01T00:00:00",
      "ExpiresAt": "2026-01-01T00:00:00",
      "ReportingNode": "node",
      "ReportingController": "nanocl.io/core",
      "Kind": "normal",
      "Action": "update",
      "Reason": "state_sync",
      "Actor": {"Kind": EventActorKind::Process}
    }))
    .unwrap()
  }

  #[test]
  fn only_completed_inventory_events_trigger_recovery() {
    let event = state_sync_event();
    assert!(event.is_process_inventory_sync());
    let mut changed = event.clone();
    changed.kind = EventKind::Error;
    assert!(!changed.is_process_inventory_sync());
    changed = event.clone();
    changed.action = NativeEventAction::Healthy.to_string();
    assert!(!changed.is_process_inventory_sync());
    changed = event.clone();
    changed.reason = "health_status".into();
    assert!(!changed.is_process_inventory_sync());
    changed = event.clone();
    changed.actor.as_mut().unwrap().key = Some("container-id".into());
    assert!(!changed.is_process_inventory_sync());
    changed = event.clone();
    changed.actor.as_mut().unwrap().kind = EventActorKind::Cargo;
    assert!(!changed.is_process_inventory_sync());
    changed.actor = None;
    assert!(!changed.is_process_inventory_sync());
  }

  #[ntex::test]
  async fn failed_recovery_keeps_consuming_workload_and_secret_events() {
    let mut events = vec![state_sync_event()];
    for kind in [
      EventActorKind::Cargo,
      EventActorKind::Vm,
      EventActorKind::Secret,
    ] {
      let mut event = state_sync_event();
      event.actor.as_mut().unwrap().kind = kind;
      event.reason = "update".into();
      events.push(event);
    }
    let handled = std::cell::Cell::new(0);
    let recoveries = std::cell::Cell::new(0);
    consume_events(
      futures::stream::iter(events.into_iter().map(Ok::<_, IoError>)),
      |_| {
        handled.set(handled.get() + 1);
        futures::future::ready(Ok(()))
      },
      || {
        recoveries.set(recoveries.get() + 1);
        futures::future::ready(Err(IoError::other("Recovery", "unavailable")))
      },
      || futures::future::ready(Ok(None)),
      Duration::from_secs(3600),
      Duration::from_secs(3600),
      INVENTORY_INTERVAL,
    )
    .await;
    // Both startup and inventory-triggered recovery fail, but all ordinary
    // events are consumed before the pending retry; EOF cancels that timer.
    assert_eq!(recoveries.get(), 2);
    assert_eq!(handled.get(), 3);
  }

  #[ntex::test]
  async fn an_open_stream_recovers_a_missed_inventory_once() {
    let (events, stream) =
      futures::channel::mpsc::unbounded::<Result<Event, IoError>>();
    let delivered = std::cell::Cell::new(0);
    let stream = stream.inspect(|_| delivered.set(delivered.get() + 1));
    let mut attempts = Vec::new();
    let step = std::cell::Cell::new(0);
    ntex::time::timeout(
      Duration::from_secs(5),
      consume_events(
        stream,
        |_| futures::future::ready(Err(IoError::other("Stream", "unexpected"))),
        || {
          attempts.push(step.get());
          futures::future::ready(if step.get() == 4 {
            Err(IoError::other("Recovery", "temporarily unavailable"))
          } else {
            Ok(())
          })
        },
        || async {
          // Hold history steady if the timer wins before both live events.
          if step.get() == 2 && delivered.get() < 2 {
            return Ok(None);
          }
          let next = step.get() + 1;
          step.set(next);
          if next == 2 {
            for _ in 0..2 {
              events.unbounded_send(Ok(state_sync_event())).unwrap();
            }
          }
          let mut event = state_sync_event();
          if next >= 4 {
            event.key = "00000000-0000-0000-0000-000000000001".parse().unwrap();
          }
          // A timeout triggers one fallback. The same marker then reappears.
          if next == 6 {
            return futures::future::pending().await;
          }
          if next == 7 {
            events.close_channel();
          }
          Ok((next >= 3).then_some(event))
        },
        Duration::from_millis(1),
        Duration::from_millis(4),
        Duration::from_millis(1),
      ),
    )
    .await
    .unwrap();
    // Bootstrap, live marker, missed marker, its retry and one fallback.
    assert_eq!(attempts, [1, 2, 4, 5, 6]);
  }

  #[ntex::test]
  async fn stalled_inventory_lookup_allows_retry_and_queued_secret() {
    let (events, stream) =
      futures::channel::mpsc::unbounded::<Result<Event, IoError>>();
    let attempts = std::cell::Cell::new(0);
    let mut handled = 0;
    timeout(
      Duration::from_secs(5),
      consume_events(
        stream,
        |_| {
          assert_eq!(attempts.get(), 2);
          handled += 1;
          futures::future::ready(Ok(()))
        },
        || {
          attempts.set(attempts.get() + 1);
          futures::future::ready(if attempts.get() == 1 {
            Err(IoError::other("Recovery", "temporarily unavailable"))
          } else {
            Ok(())
          })
        },
        || async {
          if attempts.get() == 0 {
            return Ok(None);
          }
          // A live event arrives while the retry is waiting for history.
          let mut event = state_sync_event();
          event.actor.as_mut().unwrap().kind = EventActorKind::Secret;
          events.unbounded_send(Ok(event)).unwrap();
          events.close_channel();
          futures::future::pending().await
        },
        Duration::from_millis(1),
        MAX_RECOVERY_RETRY_DELAY,
        INVENTORY_INTERVAL,
      ),
    )
    .await
    .expect("a stalled lookup blocked the proxy retry");
    assert_eq!(handled, 1);
  }

  #[ntex::test]
  async fn recovery_timer_retries_without_another_stream_event() {
    let (release, released) = futures::channel::oneshot::channel();
    let release = std::cell::RefCell::new(Some(release));
    let recoveries = std::cell::Cell::new(0);
    let handled = std::cell::Cell::new(0);
    let stream = Box::pin(futures::stream::once(async {
      released.await.unwrap();
      let mut event = state_sync_event();
      event.actor.as_mut().unwrap().kind = EventActorKind::Secret;
      Ok::<_, IoError>(event)
    }));
    ntex::time::timeout(
      Duration::from_secs(1),
      consume_events(
        stream,
        |_| {
          handled.set(handled.get() + 1);
          futures::future::ready(Ok(()))
        },
        || {
          recoveries.set(recoveries.get() + 1);
          futures::future::ready(if recoveries.get() == 1 {
            Err(IoError::other("Recovery", "temporarily unavailable"))
          } else {
            release.borrow_mut().take().unwrap().send(()).unwrap();
            Ok(())
          })
        },
        || futures::future::ready(Ok(None)),
        Duration::from_millis(1),
        Duration::from_millis(4),
        INVENTORY_INTERVAL,
      ),
    )
    .await
    .unwrap();
    assert_eq!(recoveries.get(), 2);
    assert_eq!(handled.get(), 1);
  }

  #[ntex::test]
  async fn ordinary_refresh_failure_arms_recovery_after_successful_bootstrap() {
    let (release, released) = futures::channel::oneshot::channel::<()>();
    let mut release = Some(release);
    let mut recoveries = 0;
    let event = || {
      let mut event = state_sync_event();
      event.actor.as_mut().unwrap().kind = EventActorKind::Secret;
      Ok::<_, IoError>(event)
    };
    let stream = futures::stream::iter([event(), event()]).chain(
      futures::stream::once(async {
        released.await.unwrap();
        event()
      }),
    );
    let mut refreshes = 0;
    ntex::time::timeout(
      Duration::from_secs(2),
      consume_events(
        Box::pin(stream),
        |_| {
          refreshes += 1;
          futures::future::ready(Err(IoError::other("Secret", "unavailable")))
        },
        || {
          recoveries += 1;
          if recoveries == 2 {
            release.take().unwrap().send(()).unwrap();
          }
          futures::future::ready(Ok(()))
        },
        || futures::future::ready(Ok(None)),
        Duration::from_millis(1),
        Duration::from_millis(4),
        INVENTORY_INTERVAL,
      ),
    )
    .await
    .unwrap();
    assert_eq!(refreshes, 3);
    assert_eq!(recoveries, 2);
  }

  #[ntex::test]
  async fn yielding_event_handlers_and_recovery_never_overlap() {
    async fn yield_once() {
      let mut yielded = false;
      futures::future::poll_fn(move |cx| {
        if yielded {
          std::task::Poll::Ready(())
        } else {
          yielded = true;
          cx.waker().wake_by_ref();
          std::task::Poll::Pending
        }
      })
      .await;
    }

    let mut workload = state_sync_event();
    workload.actor.as_mut().unwrap().kind = EventActorKind::Cargo;
    let events = [workload.clone(), state_sync_event(), workload];
    let active = std::cell::Cell::new(None);
    let order = std::cell::RefCell::new(Vec::new());
    let consume = consume_events(
      futures::stream::iter(events.into_iter().map(Ok::<_, IoError>)),
      |_| async {
        assert_eq!(active.replace(Some("handler")), None);
        order.borrow_mut().push("handler started");
        yield_once().await;
        assert_eq!(active.take(), Some("handler"));
        order.borrow_mut().push("handler completed");
        Ok(())
      },
      || async {
        assert_eq!(active.replace(Some("recovery")), None);
        order.borrow_mut().push("recovery started");
        yield_once().await;
        assert_eq!(active.take(), Some("recovery"));
        order.borrow_mut().push("recovery completed");
        Ok(())
      },
      || futures::future::ready(Ok(None)),
      Duration::from_secs(1),
      Duration::from_secs(30),
      INVENTORY_INTERVAL,
    );
    futures::pin_mut!(consume);
    // Every operation yields while the remaining stream events are ready.
    // None may start another operation before its current one completes.
    for _ in 0..4 {
      assert!(futures::poll!(consume.as_mut()).is_pending());
    }
    assert!(futures::poll!(consume.as_mut()).is_ready());
    assert_eq!(active.get(), None);
    assert_eq!(
      *order.borrow(),
      [
        "recovery started",
        "recovery completed",
        "handler started",
        "handler completed",
        "recovery started",
        "recovery completed",
        "handler started",
        "handler completed",
      ]
    );
  }

  fn cargo(actual: ObjPsStatusKind) -> CargoInspect {
    CargoInspect {
      namespace_name: "global".to_owned(),
      created_at: chrono::Utc::now().naive_utc(),
      instance_total: 0,
      instance_running: 0,
      status: nanocld_client::stubs::system::ObjPsStatus {
        actual,
        ..Default::default()
      },
      spec: nanocld_client::stubs::cargo_spec::CargoSpecRevision {
        name: "api".to_owned(),
        cargo_key: "global.api".to_owned(),
        ..Default::default()
      },
      instances: Vec::new(),
    }
  }

  #[test]
  fn only_committed_start_is_ready_for_route_refresh() {
    assert!(cargo_has_committed_start(&cargo(ObjPsStatusKind::Start)));
    for status in [
      ObjPsStatusKind::Starting,
      ObjPsStatusKind::Updating,
      ObjPsStatusKind::Fail,
      ObjPsStatusKind::Stop,
    ] {
      assert!(!cargo_has_committed_start(&cargo(status)));
    }
  }

  #[test]
  fn cargo_promotion_refreshes_proxy_once_for_its_readiness_kind() {
    // Healthless and explicitly disabled healthchecks both retain aggregate
    // health Unknown and hand off on Start.
    let healthless = cargo(ObjPsStatusKind::Start);
    assert!(cargo_event_refreshes_route(
      &healthless,
      &NativeEventAction::Start
    ));
    assert!(!cargo_event_refreshes_route(
      &healthless,
      &NativeEventAction::Healthy
    ));
    assert!(!cargo_event_refreshes_route(
      &healthless,
      &NativeEventAction::Update
    ));

    let mut healthchecked = cargo(ObjPsStatusKind::Start);
    healthchecked.status.health = ObjPsHealthStatusKind::Healthy;
    assert!(!cargo_event_refreshes_route(
      &healthchecked,
      &NativeEventAction::Start
    ));
    assert!(cargo_event_refreshes_route(
      &healthchecked,
      &NativeEventAction::Healthy
    ));
    assert!(!cargo_event_refreshes_route(
      &healthchecked,
      &NativeEventAction::Update
    ));

    healthchecked.status.actual = ObjPsStatusKind::Updating;
    assert!(!cargo_event_refreshes_route(
      &healthchecked,
      &NativeEventAction::Healthy
    ));
  }

  #[test]
  fn workload_attributes_are_shared_by_cargo_and_vm_events() {
    let attributes = Some(serde_json::json!({
      "Name": "database",
      "Namespace": "private",
    }));
    assert_eq!(
      get_workload_attributes(&attributes).unwrap(),
      ("database".to_owned(), "private".to_owned())
    );
  }
}
