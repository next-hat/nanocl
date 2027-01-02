use std::collections::HashMap;

use diesel::prelude::*;

use nanocl_error::io::{IoError, IoResult};
use nanocl_stubs::system::{Event, EventPartial};

use crate::{
  gen_sql_multiple, gen_sql_order_by, gen_sql_query,
  models::{ColumnType, EventDb, SystemState},
  schema::events,
};

use super::{
  generic::*,
  operation::{TransactionResult, run_query_owned, transaction},
};

/// Record the observed transition and its lifecycle events together. A failed
/// insert leaves the old status eligible for the next scan. Publish to the
/// local event loop only once, after commit, while the
/// database worker still owns the lifecycle guard.
pub(super) async fn run_observation_owned<G, F>(
  state: &SystemState,
  keepalive: G,
  events: Vec<EventPartial>,
  write: F,
) -> IoResult<bool>
where
  G: Send + 'static,
  F: FnOnce(&mut SqliteConnection) -> TransactionResult<bool> + Send + 'static,
{
  let sender = state.inner.event_emitter.clone();
  let rows = events
    .into_iter()
    .map(EventDb::try_from)
    .collect::<IoResult<Vec<_>>>()?;
  run_query_owned(&state.inner.pool, keepalive, move |conn| {
    let changed = transaction(conn, |conn| {
      if !write(conn)? {
        return Ok(false);
      }
      if !rows.is_empty() {
        if sender.is_closed() {
          return Err(
            IoError::interrupted("Runtime observation", "Event emitter closed")
              .into(),
          );
        }
        diesel::insert_into(events::table)
          .values(rows.clone())
          .execute(conn)?;
      }
      Ok(true)
    })?;
    if changed {
      for row in rows {
        sender.unbounded_send(row.try_into()?).map_err(|err| {
          IoError::interrupted("Event Emitter", &err.to_string())
        })?;
      }
    }
    Ok(changed)
  })
  .await
}

impl RepositoryBase for EventDb {
  fn get_columns<'a>() -> HashMap<&'a str, (ColumnType, &'a str)> {
    HashMap::from([
      ("key", (ColumnType::Uuid, "events.key")),
      (
        "reporting_node",
        (ColumnType::Text, "events.reporting_node"),
      ),
      (
        "reporting_controller",
        (ColumnType::Text, "events.reporting_controller"),
      ),
      ("kind", (ColumnType::Text, "events.kind")),
      ("note", (ColumnType::Text, "events.note")),
      ("action", (ColumnType::Text, "events.action")),
      ("reason", (ColumnType::Text, "events.reason")),
      ("actor", (ColumnType::Json, "events.actor")),
      (
        "actor_run_key",
        (
          ColumnType::Text,
          "json_extract(events.actor, '$.Attributes.RunKey')",
        ),
      ),
      ("related", (ColumnType::Json, "events.related")),
      (
        "related_run_key",
        (
          ColumnType::Text,
          // Docker puts the Job run label on the Process actor.
          "COALESCE(json_extract(events.related, '$.Attributes.RunKey'), \
           CASE WHEN json_extract(events.related, '$.Kind') = 'Job' \
                 AND json_extract(events.actor, '$.Kind') = 'Process' \
           THEN json_extract(events.actor, '$.Attributes.\"io.nanocl.job.run\"') END)",
        ),
      ),
      ("metadata", (ColumnType::Json, "events.metadata")),
      ("created_at", (ColumnType::Timestamptz, "events.created_at")),
    ])
  }
}

impl RepositoryCreate for EventDb {}

impl RepositoryReadBy for EventDb {
  type Output = EventDb;

  fn get_pk() -> &'static str {
    "key"
  }

  fn gen_read_query(
    filter: &nanocl_stubs::generic::GenericFilter,
    is_multiple: bool,
  ) -> impl diesel::query_dsl::methods::LoadQuery<
    'static,
    diesel::SqliteConnection,
    Self::Output,
  >
  where
    Self::Output: Sized,
  {
    let mut query = events::table.into_boxed();
    let columns = Self::get_columns();
    query = gen_sql_query!(query, filter, columns);
    if let Some(orders) = &filter.order_by {
      query = gen_sql_order_by!(query, orders, columns);
    } else {
      query = query.order(events::created_at.desc());
    }
    if is_multiple {
      gen_sql_multiple!(query, filter);
    }
    query
  }
}

impl RepositoryCountBy for EventDb {
  fn gen_count_query(
    filter: &nanocl_stubs::generic::GenericFilter,
  ) -> impl diesel::query_dsl::methods::LoadQuery<
    'static,
    diesel::SqliteConnection,
    i64,
  > {
    let mut query = events::table.into_boxed();
    let columns = Self::get_columns();
    gen_sql_query!(query, filter, columns).count()
  }
}

impl RepositoryReadByTransform for EventDb {
  type NewOutput = Event;

  fn transform(input: Self::Output) -> IoResult<Self::NewOutput> {
    Self::NewOutput::try_from(input)
  }
}

#[cfg(test)]
mod tests {
  use nanocl_stubs::generic::{GenericClause, GenericFilter, GenericWhere};

  use super::*;

  #[test]
  fn text_filters_preserve_escaped_prefixes_and_reject_unknown_fields() {
    let sql = |key: &str, clause| {
      let filter = GenericFilter::new().r#where(key, clause);
      let mut query = events::table.into_boxed();
      let columns = EventDb::get_columns();
      let query = gen_sql_query!(query, filter, columns);
      diesel::debug_query::<diesel::sqlite::Sqlite, _>(&query).to_string()
    };
    let prefix = sql("kind", GenericClause::Like(r"Web\_\%[ab]*?%".into()));
    assert!(prefix.contains("events.kind GLOB ?"));
    assert!(prefix.contains("Web_%[[]ab][*][?]*"));
    let exclude = sql("kind", GenericClause::NotLike("A_b%".into()));
    assert!(exclude.contains("events.kind NOT GLOB ?"));
    assert!(exclude.contains("A?b*"));
    assert!(sql("kind", GenericClause::Like("bad\\".into())).contains("0=1"));
    assert!(sql("unknown", GenericClause::IsNotNull).contains("0=1"));
    assert!(sql("key", GenericClause::Eq("invalid".into())).contains("0=1"));
  }

  #[test]
  fn event_filters_bind_utc_instants_and_reject_invalid_dates() {
    let sql = |clause| {
      let filter = GenericFilter::new().r#where("created_at", clause);
      let mut query = events::table.into_boxed();
      let columns = EventDb::get_columns();
      let query = gen_sql_query!(query, filter, columns);
      diesel::debug_query::<diesel::sqlite::Sqlite, _>(&query).to_string()
    };
    let midnight = sql(GenericClause::Ge("2026-10-25".into()));
    assert_eq!(
      midnight,
      sql(GenericClause::Ge("2026-10-25T02:00:00+02:00".into()))
    );
    assert!(midnight.contains("events.created_at >= ?"));
    let nanoseconds =
      sql(GenericClause::Eq("2026-10-25T00:00:00.000000123Z".into()));
    assert!(nanoseconds.contains(".000000123Z"));
    assert!(sql(GenericClause::Ge("invalid".into())).contains("0=1"));
    assert!(
      sql(GenericClause::NotIn(vec!["2026-02-30".into()])).contains("0=1")
    );
  }

  #[test]
  fn event_run_key_filters_compile_to_scoped_json_text_predicates() {
    let filter = GenericFilter {
      r#where: Some(GenericWhere {
        conditions: HashMap::from([(
          "actor_run_key".into(),
          GenericClause::Eq("run-id".into()),
        )]),
        or: Some(vec![HashMap::from([(
          "related_run_key".into(),
          GenericClause::IsNull,
        )])]),
      }),
      ..Default::default()
    };
    let mut query = events::table.into_boxed();
    let columns = EventDb::get_columns();
    let query = gen_sql_query!(query, filter, columns);
    let sql =
      diesel::debug_query::<diesel::sqlite::Sqlite, _>(&query).to_string();
    assert!(
      sql.contains("json_extract(events.actor, '$.Attributes.RunKey') = ?")
    );
    assert!(sql.contains(
      "COALESCE(json_extract(events.related, '$.Attributes.RunKey')"
    ));
    assert!(sql.contains("json_extract(events.related, '$.Kind') = 'Job'"));
    assert!(sql.contains("json_extract(events.actor, '$.Kind') = 'Process'"));
    assert!(sql.contains(
      "json_extract(events.actor, '$.Attributes.\"io.nanocl.job.run\"') END) IS NULL"
    ));
  }
}
