//! Fence Docker updates with the existing lifecycle mutex. Only publish a
//! revision after readback. SQL retries never repeat a Docker operation.
use super::generic::*;
use super::operation::{
  self, TransactionResult, conflict, run_query_owned, transaction,
};
use crate::{
  models::{
    CargoDb, CargoReplicaDb, CreationSpecs, DistributedMutexDb, JobDb,
    JobRunDb, JobRunStepDb, ObjPsStatusDb, OperationDb, OperationGuard, Pool,
    ResizeSnapshot, ResourceIncarnationDb, SpecDb,
  },
  schema::{
    cargoes, distributed_mutexes, job_run_steps, job_runs, jobs,
    object_process_statuses, operations, specs,
  },
};
use diesel::prelude::*;
use nanocl_error::io::{IoError, IoResult};
use nanocl_stubs::{resize::ContainerResizeOptions, system::ObjPsStatusKind};

fn cargo_status(
  wanted: &str,
  actual: &str,
) -> TransactionResult<ObjPsStatusKind> {
  match (wanted, actual) {
    ("start", "start") => Ok(ObjPsStatusKind::Start),
    ("start", "fail") => Ok(ObjPsStatusKind::Fail),
    ("start", "finish") => Ok(ObjPsStatusKind::Finish),
    ("stop", "stop") => Ok(ObjPsStatusKind::Stop),
    ("create", "create") => Ok(ObjPsStatusKind::Create),
    _ => Err(conflict("Resize requires a settled Cargo")),
  }
}

fn snapshot(
  conn: &mut PgConnection,
  op: &OperationDb,
  options: &ContainerResizeOptions,
) -> TransactionResult<(ResourceIncarnationDb, ResizeSnapshot)> {
  let identity = operation::lock_incarnation(conn, op.incarnation_key)?;
  let key = &op.resource_key;
  if identity.deleted_at.is_some()
    || identity.resource_kind != op.resource_kind
    || identity.resource_key != *key
  {
    return Err(conflict("Resize incarnation changed"));
  }
  if let Some(previous) = identity.current_operation_key
    && operations::table
      .find(previous)
      .for_update()
      .first::<OperationDb>(conn)?
      .outcome
      .is_none()
  {
    return Err(conflict("Pending lifecycle operation"));
  }
  let mutex = distributed_mutexes::table
    .find(op.key)
    .for_update()
    .first::<DistributedMutexDb>(conn)?;
  if mutex.resource_kind != op.resource_kind
    || mutex.resource_key != *key
    || mutex.action != "resize"
    || mutex.node_key != op.node_name
    || mutex.expires_at <= chrono::Utc::now()
  {
    return Err(conflict("Resize no longer owns its mutex"));
  }
  let snapshot = match op.resource_kind.as_str() {
    "Cargo" => {
      let live = cargoes::table
        .find(key)
        .for_update()
        .first::<CargoDb>(conn)?;
      if live.incarnation_key != identity.key
        || live.spec_key != options.expected_spec_key
        || options.expected_run_key.is_some()
      {
        return Err(conflict("Cargo changed before resize"));
      }
      let status = object_process_statuses::table
        .find(live.status_key)
        .for_update()
        .first::<ObjPsStatusDb>(conn)?;
      let status = cargo_status(&status.wanted, &status.actual)?;
      let slots = CargoReplicaDb::runtime_slots_on_conn(key, conn, true)?;
      ResizeSnapshot::Cargo { slots, status }
    }
    "Job" => {
      let live = jobs::table.find(key).for_update().first::<JobDb>(conn)?;
      if live.incarnation_key != identity.key
        || live.spec_key != options.expected_spec_key
        || live.current_run_key != options.expected_run_key
      {
        return Err(conflict("Job revision or run changed before resize"));
      }
      let mut steps = Vec::new();
      let local_run = if let Some(id) = live.current_run_key {
        let run = job_runs::table
          .find(id)
          .for_update()
          .first::<JobRunDb>(conn)?;
        if run.incarnation_key != identity.key || run.job_name != *key {
          return Err(conflict("Job run belongs to another incarnation"));
        }
        if run.finished_at.is_none() {
          let start = operations::table
            .find(run.operation_key)
            .first::<OperationDb>(conn)?;
          if run.cancellation_requested
            || !matches!(run.state.as_str(), "Running" | "Pending")
            || start.incarnation_key != identity.key
            || start.spec_key != run.spec_key
            || start.resource_kind != "Job"
            || start.resource_key != *key
            || start.action != "start"
            || start.outcome.as_deref() != Some("completed")
          {
            return Err(conflict("Job execution is not active and settled"));
          }
          if start.node_name == op.node_name {
            steps = job_run_steps::table
              .filter(job_run_steps::run_key.eq(id))
              .order(job_run_steps::step_index)
              .for_update()
              .load::<JobRunStepDb>(conn)?;
            Some(run)
          } else if options.verify_only {
            // The inspected spec and current run are still pinned. Do not
            // claim a Docker readback on another node.
            None
          } else {
            return Err(conflict(
              "An active Job must be resized on its execution node",
            ));
          }
        } else {
          None
        }
      } else {
        None
      };
      ResizeSnapshot::Job { local_run, steps }
    }
    _ => return Err(conflict("Unknown resize target")),
  };
  Ok((identity, snapshot))
}

impl ResizeSnapshot {
  pub(crate) async fn read(
    op: &OperationDb,
    options: &ContainerResizeOptions,
    pool: &Pool,
  ) -> IoResult<Self> {
    let (op, options) = (op.clone(), options.clone());
    run_query_owned(pool, (), move |conn| {
      transaction(conn, |conn| {
        snapshot(conn, &op, &options).map(|(_, snapshot)| snapshot)
      })
    })
    .await
  }

  pub(crate) async fn save(
    self,
    op: OperationDb,
    spec: SpecDb,
    options: ContainerResizeOptions,
    creations: CreationSpecs,
    guard: OperationGuard,
    pool: &Pool,
  ) -> IoResult<()> {
    let evidence = match &self {
      Self::Cargo { .. } => serde_json::json!({"CreationSpecs":creations}),
      Self::Job { .. } => {
        serde_json::json!({"RunKey":options.expected_run_key})
      }
    };
    run_query_owned(pool, guard, move |conn| {
      transaction(conn, |conn| {
        let (identity, now) = snapshot(conn, &op, &options)?;
        if now != self {
          return Err(conflict("Resize targets changed during Docker update"));
        }
        if spec.key == options.expected_spec_key {
          // Verification and drift repair publish no operation. Release
          // their exact mutex in the same transaction as the final check.
          return operation::delete_exact_mutex(conn, &op);
        }
        diesel::insert_into(specs::table)
          .values(&spec)
          .execute(conn)?;
        operation::accept_on_conn(conn, &identity, &op)?;
        match &self {
          Self::Cargo { .. } => {
            diesel::update(cargoes::table.find(&op.resource_key))
              .set(cargoes::spec_key.eq(spec.key))
              .execute(conn)?;
          }
          Self::Job { .. } => {
            diesel::update(jobs::table.find(&op.resource_key))
              .set((
                jobs::spec_key.eq(spec.key),
                jobs::updated_at.eq(spec.created_at),
              ))
              .execute(conn)?;
          }
        }
        operation::complete_on_conn(conn, &op, "completed", Some(&evidence))
      })
    })
    .await
  }
}

impl CargoDb {
  pub(crate) async fn resized_creations(
    incarnation: uuid::Uuid,
    spec: uuid::Uuid,
    pool: &Pool,
  ) -> IoResult<CreationSpecs> {
    Ok(
      Self::resize_evidence(incarnation, Some(spec), pool)
        .await?
        .map(|(_, ids)| ids)
        .unwrap_or_default(),
    )
  }

  /// During recovery the desired revision already points at the interrupted
  /// rollout. Look up the last completed resize for this incarnation and
  /// require its exact IDs and creation labels before using that revision.
  pub(crate) async fn resize_evidence(
    incarnation: uuid::Uuid,
    spec: Option<uuid::Uuid>,
    pool: &Pool,
  ) -> IoResult<Option<(uuid::Uuid, CreationSpecs)>> {
    run_query_owned(pool, (), move |conn| {
      let mut query = operations::table
        .filter(operations::incarnation_key.eq(incarnation))
        .filter(operations::resource_kind.eq("Cargo"))
        .filter(operations::action.eq("resize"))
        .filter(operations::outcome.eq("completed"))
        .into_boxed();
      if let Some(key) = spec {
        query = query.filter(operations::spec_key.eq(key));
      }
      let row = query
        .order((operations::completed_at.desc(), operations::key.desc()))
        .select((operations::spec_key, operations::diagnostic))
        .first::<(uuid::Uuid, Option<serde_json::Value>)>(conn)
        .optional()
        .map_err(Self::map_err)?;
      let Some((revision, diagnostic)) = row else {
        return Ok(None);
      };
      let evidence = diagnostic.ok_or_else(|| {
        IoError::invalid_data("Cargo resize", "Missing creation evidence")
      })?;
      let ids = serde_json::from_value(evidence["CreationSpecs"].clone())?;
      Ok(Some((revision, ids)))
    })
    .await
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn container_resize_allows_settled_failures_and_rejects_transitions() {
    for actual in ["start", "fail", "finish"] {
      assert_eq!(cargo_status("start", actual).unwrap().to_string(), actual);
    }
    for actual in ["create", "stop"] {
      assert!(cargo_status(actual, actual).is_ok());
    }
    for actual in [
      "starting",
      "updating",
      "stopping",
      "destroying",
      "unknown",
      "stop",
    ] {
      assert!(cargo_status("start", actual).is_err());
    }
    assert!(cargo_status("stop", "start").is_err());
  }
}
