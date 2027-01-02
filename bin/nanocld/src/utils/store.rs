use std::{
  fs::{DirBuilder, OpenOptions},
  os::unix::fs::{DirBuilderExt, OpenOptionsExt},
  path::Path,
  time::Duration,
};

use diesel::{
  connection::SimpleConnection,
  prelude::*,
  r2d2::{ConnectionManager, CustomizeConnection, Error, Pool as R2D2Pool},
  sql_types::{BigInt, Bool, Jsonb, Nullable, Text, TimestamptzSqlite},
  sqlite::SqliteFunctionBehavior,
};
use diesel_migrations::{
  EmbeddedMigrations, MigrationHarness, embed_migrations,
};
use nanocl_error::io::{FromIo, IoError, IoResult};
use serde_json::Value;

use crate::models::{DBConn, JournalMode, Pool, SqliteSettings};

const MIGRATIONS: EmbeddedMigrations = embed_migrations!("./migrations");

#[diesel::declare_sql_function]
extern "SQL" {
  fn json_contains(document: Nullable<Jsonb>, needle: Jsonb) -> Bool;
  fn json_has_key(document: Nullable<Jsonb>, key: Text) -> Bool;
}

/// A top-level array may contain a primitive directly. Inside an object or
/// another array the structure of the requested value must match.
fn contains(document: &Value, needle: &Value) -> bool {
  if let Value::Array(items) = document
    && !needle.is_array()
    && !needle.is_object()
  {
    return items.iter().any(|item| contains_value(item, needle));
  }
  contains_value(document, needle)
}

fn contains_value(document: &Value, needle: &Value) -> bool {
  match (document, needle) {
    (Value::Object(object), Value::Object(fields)) => {
      fields.iter().all(|(key, expected)| {
        object
          .get(key)
          .is_some_and(|actual| contains_value(actual, expected))
      })
    }
    (Value::Array(items), Value::Array(values)) => values
      .iter()
      .all(|expected| items.iter().any(|item| contains_value(item, expected))),
    (Value::Number(a), Value::Number(b)) if a.is_f64() != b.is_f64() => {
      // Avoid rounding a large integer to the same f64 as its neighbour.
      let (int, float) = if a.is_f64() { (b, a) } else { (a, b) };
      let Some(float) = float.as_f64() else {
        return false;
      };
      let int = int
        .as_i64()
        .map(i128::from)
        .or_else(|| int.as_u64().map(i128::from));
      float.fract() == 0.0 && int == Some(float as i128)
    }
    _ => document == needle,
  }
}

fn has_key(document: &Value, key: &str) -> bool {
  match document {
    Value::Object(object) => object.contains_key(key),
    Value::Array(items) => items.iter().any(|v| v.as_str() == Some(key)),
    Value::String(value) => value == key,
    _ => false,
  }
}

impl CustomizeConnection<SqliteConnection, Error> for SqliteSettings {
  fn on_acquire(&self, conn: &mut SqliteConnection) -> Result<(), Error> {
    conn
      .batch_execute(
        "PRAGMA busy_timeout = 5000;
       PRAGMA foreign_keys = ON;
       PRAGMA synchronous = FULL;",
      )
      .map_err(Error::QueryError)?;
    conn.register_sql_function::<
      (Nullable<Jsonb>, Jsonb),
      Bool,
      (Option<Value>, Value),
      bool,
      _,
    >(
      "json_contains",
      SqliteFunctionBehavior::DETERMINISTIC,
      |(doc, needle)| doc.is_some_and(|doc| contains(&doc, &needle)),
    ).map_err(Error::QueryError)?;
    conn.register_sql_function::<
      (Nullable<Jsonb>, Text),
      Bool,
      (Option<Value>, String),
      bool,
      _,
    >(
      "json_has_key",
      SqliteFunctionBehavior::DETERMINISTIC,
      |(doc, key)| doc.is_some_and(|doc| has_key(&doc, &key)),
    ).map_err(Error::QueryError)
  }
}

pub fn get_pool_conn(pool: &Pool) -> IoResult<DBConn> {
  pool.get().map_err(|err| {
    IoError::with_context(
      "SQLite connection",
      std::io::Error::new(std::io::ErrorKind::NotConnected, err),
    )
  })
}

/// Return whether a history table filled its batch. Each DELETE commits on
/// its own, so a busy event stream cannot starve the other writers.
pub(crate) async fn purge_expired(
  pool: &Pool,
  history: bool,
) -> IoResult<bool> {
  crate::repositories::operation::run_query_owned(pool, (), move |conn| {
    purge_expired_on_conn(conn, chrono::Utc::now(), history)
  })
  .await
}

fn purge_expired_on_conn(
  conn: &mut SqliteConnection,
  now: chrono::DateTime<chrono::Utc>,
  history: bool,
) -> IoResult<bool> {
  use crate::schema::distributed_mutexes;
  const BATCH: i64 = 1000;
  let expired =
    distributed_mutexes::table.filter(distributed_mutexes::expires_at.le(now));
  diesel::delete(expired)
    .execute(conn)
    .map_err(|err| err.map_err_context(|| "Expire locks"))?;
  let mut more = false;
  if history {
    for statement in [
      "DELETE FROM events WHERE rowid IN (
         SELECT rowid FROM events WHERE expires_at <= ?
         ORDER BY expires_at LIMIT ?
       )",
      "DELETE FROM metrics WHERE rowid IN (
         SELECT rowid FROM metrics WHERE expires_at <= ?
         ORDER BY expires_at LIMIT ?
       )",
    ] {
      let count = diesel::sql_query(statement)
        .bind::<TimestamptzSqlite, _>(now)
        .bind::<BigInt, _>(BATCH)
        .execute(conn)
        .map_err(|err| err.map_err_context(|| "Expire history"))?;
      more |= count == BATCH as usize;
    }
  }
  Ok(more)
}

fn open_store(dir: &Path) -> IoResult<Pool> {
  DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
  if !dir.symlink_metadata()?.is_dir() || dir.join("data").try_exists()? {
    return Err(IoError::invalid_data(
      "SQLite",
      "Expected a local store directory without legacy data. \
       Use a fresh state directory and reapply Statefiles.",
    ));
  }
  let path = dir.join("nanocl.sqlite3");
  // Closing a second descriptor for an open SQLite file can release the
  // process's POSIX locks. Only open a file here when creating it.
  match OpenOptions::new()
    .write(true)
    .create_new(true)
    .mode(0o600)
    .open(&path)
  {
    Ok(_) => {}
    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
      if !path.symlink_metadata()?.is_file() {
        return Err(IoError::invalid_data(
          "SQLite",
          "Expected a regular database file",
        ));
      }
    }
    Err(err) => return Err(err.into()),
  }
  let path = path
    .to_str()
    .ok_or_else(|| IoError::invalid_data("SQLite", "Invalid database path"))?;
  let manager = ConnectionManager::<SqliteConnection>::new(path);
  let pool = R2D2Pool::builder()
    .max_size(4)
    .min_idle(Some(1))
    .connection_timeout(Duration::from_secs(10))
    .connection_customizer(Box::new(SqliteSettings))
    .build(manager)
    .map_err(|err| IoError::other("SQLite pool", &err.to_string()))?;
  let mut conn = get_pool_conn(&pool)?;
  let mode = diesel::sql_query("PRAGMA journal_mode = WAL")
    .get_result::<JournalMode>(&mut conn)
    .map_err(|err| IoError::other("SQLite WAL", &err.to_string()))?;
  if mode.journal_mode != "wal" {
    return Err(IoError::other(
      "SQLite",
      "Cannot enable WAL on the state directory",
    ));
  }
  conn
    .run_pending_migrations(MIGRATIONS)
    .map_err(|err| IoError::other("SQLite migration", &err.to_string()))?;
  Ok(pool)
}

/// The daemon installation lock is held before opening this local store.
pub async fn init(state_dir: &str) -> IoResult<Pool> {
  let dir = Path::new(state_dir).join("store");
  ntex::rt::spawn_blocking(move || open_store(&dir))
    .await
    .map_err(|err| IoError::interrupted("SQLite", &err.to_string()))?
}

#[cfg(test)]
mod tests {
  use super::{contains, has_key};
  use serde_json::json;

  #[test]
  fn sqlite_migrations_and_storage_types_round_trip() {
    use crate::{
      models::{DbUuid, MetricDb, SecretDb, SqliteSettings},
      schema::{metrics, secrets},
    };
    use diesel::{
      prelude::*, r2d2::CustomizeConnection, result::DatabaseErrorKind,
    };
    use diesel_migrations::MigrationHarness;

    let mut conn = SqliteConnection::establish(":memory:").unwrap();
    SqliteSettings.on_acquire(&mut conn).unwrap();
    conn.run_pending_migrations(super::MIGRATIONS).unwrap();
    assert!(
      conn
        .run_pending_migrations(super::MIGRATIONS)
        .unwrap()
        .is_empty()
    );
    let now = "2026-09-26T01:00:00.123456789+01:00"
      .parse::<chrono::DateTime<chrono::Utc>>()
      .unwrap();
    let data =
      json!({"a.b": ["one", "two"], "text": "line\n\"two\"", "enabled": true});
    let key = uuid::Uuid::new_v4();
    let metric = MetricDb {
      key,
      node_name: "test".into(),
      kind: "test".into(),
      created_at: now,
      expires_at: now + chrono::Duration::days(1),
      data: data.clone(),
      note: None,
    };
    diesel::insert_into(metrics::table)
      .values(metric)
      .execute(&mut conn)
      .unwrap();
    let saved = metrics::table
      .find(DbUuid(key))
      .filter(super::json_contains(
        metrics::data.nullable(),
        json!({"a.b": ["two"]}),
      ))
      .filter(super::json_has_key(metrics::data.nullable(), "a.b"))
      .first::<MetricDb>(&mut conn)
      .unwrap();
    assert_eq!(saved.key, key);
    assert_eq!(saved.created_at, now);
    assert_eq!(saved.data, data);
    let secret = SecretDb {
      key: "test".into(),
      created_at: now,
      updated_at: now,
      kind: "test".into(),
      immutable: true,
      data,
      metadata: None,
    };
    let saved = diesel::insert_into(secrets::table)
      .values(&secret)
      .get_result::<SecretDb>(&mut conn)
      .unwrap();
    assert!(saved.immutable);
    assert!(saved.metadata.is_none());
    assert_eq!(saved.data, secret.data);
    for invalid in [
      "UPDATE secrets SET immutable = 2",
      "UPDATE metrics SET data = '{}'",
      "UPDATE metrics SET key = x'00'",
    ] {
      assert!(
        matches!(
          diesel::sql_query(invalid).execute(&mut conn),
          Err(diesel::result::Error::DatabaseError(
            DatabaseErrorKind::CheckViolation,
            _
          ))
        ),
        "{invalid}"
      );
    }
    let orphan = diesel::sql_query(
      "INSERT INTO networks (key, name, created_at, updated_at, node_name, data)
       SELECT 'a', 'a', created_at, created_at, 'missing', data FROM metrics",
    ).execute(&mut conn);
    assert!(matches!(
      orphan,
      Err(diesel::result::Error::DatabaseError(
        DatabaseErrorKind::ForeignKeyViolation,
        _
      ))
    ));
    conn.revert_all_migrations(super::MIGRATIONS).unwrap();
    conn.run_pending_migrations(super::MIGRATIONS).unwrap();
    assert_eq!(
      metrics::table.count().get_result::<i64>(&mut conn).unwrap(),
      0
    );
  }

  #[test]
  fn sqlite_expiry_removes_locks_before_the_next_history_sweep() {
    use crate::{
      models::SqliteSettings,
      schema::{distributed_mutexes, events, metrics},
    };
    use diesel::{
      prelude::*, r2d2::CustomizeConnection, sql_types::TimestamptzSqlite,
    };
    use diesel_migrations::MigrationHarness;

    let mut conn = SqliteConnection::establish(":memory:").unwrap();
    SqliteSettings.on_acquire(&mut conn).unwrap();
    conn.run_pending_migrations(super::MIGRATIONS).unwrap();
    let now = chrono::DateTime::UNIX_EPOCH;
    let later = now + chrono::Duration::nanoseconds(1);
    for (name, expires) in [("due", now), ("live", later)] {
      diesel::sql_query(
        "INSERT INTO metrics (key, created_at, expires_at, node_name, kind, data)
         VALUES (randomblob(16), ?, ?, ?, 'test', jsonb('{}'))",
      )
      .bind::<TimestamptzSqlite, _>(now)
      .bind::<TimestamptzSqlite, _>(expires)
      .bind::<diesel::sql_types::Text, _>(name)
      .execute(&mut conn).unwrap();
    }
    diesel::sql_query(
      "INSERT INTO events (key, created_at, expires_at, reporting_node,
        reporting_controller, kind, action, reason)
       SELECT key, created_at, expires_at, node_name, 'core', 'normal', 'start', 'test'
       FROM metrics",
    ).execute(&mut conn).unwrap();
    diesel::sql_query(
      "INSERT INTO distributed_mutexes (key, acquired_at, expires_at, resource_key,
        resource_kind, action, node_key, acquired_by)
       SELECT key, created_at, expires_at, node_name, 'Cargo', 'start', 'node', 'test'
       FROM metrics",
    ).execute(&mut conn).unwrap();
    assert!(!super::purge_expired_on_conn(&mut conn, now, false).unwrap());
    assert_eq!(
      distributed_mutexes::table
        .select(distributed_mutexes::resource_key)
        .load::<String>(&mut conn)
        .unwrap(),
      ["live"]
    );
    assert_eq!(
      metrics::table.count().get_result::<i64>(&mut conn).unwrap(),
      2
    );
    assert_eq!(
      events::table.count().get_result::<i64>(&mut conn).unwrap(),
      2
    );
    assert!(!super::purge_expired_on_conn(&mut conn, now, true).unwrap());
    assert_eq!(
      metrics::table
        .select(metrics::node_name)
        .load::<String>(&mut conn)
        .unwrap(),
      ["live"]
    );
    assert_eq!(
      events::table
        .select(events::reporting_node)
        .load::<String>(&mut conn)
        .unwrap(),
      ["live"]
    );
  }

  #[test]
  fn json_filters_preserve_structure_and_literal_label_keys() {
    let actor = json!({"Labels": {"io.nanocl.job.run": "r1", "extra": null},
      "Ports": [{"Port": 443, "Protocol": "tcp"}, {"Port": 80}], "Names": ["a", "b"]});
    assert!(contains(
      &actor,
      &json!({"Labels": {"io.nanocl.job.run": "r1"}})
    ));
    assert!(contains(&actor, &json!({"Labels": {"extra": null}})));
    assert!(!contains(&actor, &json!({"Labels": {"missing": null}})));
    assert!(contains(
      &actor,
      &json!({"Ports": [{"Port": 80}, {"Port": 443.0}]})
    ));
    assert!(contains(&actor, &json!({"Names": ["b", "b", "a"]})));
    assert!(!contains(&actor, &json!({"Names": "a"})));
    assert!(!contains(&json!([[1]]), &json!([1])));
    assert!(!contains(
      &json!(9007199254740993_u64),
      &json!(9007199254740992.0)
    ));
    assert!(contains(&actor["Names"], &json!("a")));
    assert!(has_key(&actor["Labels"], "io.nanocl.job.run"));
    assert!(!has_key(&actor, "io.nanocl.job.run"));
    assert!(has_key(&actor["Names"], "a"));
  }
}
