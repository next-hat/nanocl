use diesel::SqliteConnection;
use diesel::r2d2::{ConnectionManager, Pool as R2D2Pool, PooledConnection};

mod storage;
pub(crate) use storage::{
  DbUuid, JournalMode, OptionalUuid, SqlUuid, SqliteSettings,
};

mod ws;
pub use ws::*;

#[cfg(feature = "dev")]
mod api_error;
#[cfg(feature = "dev")]
pub(crate) use api_error::*;

mod node;
pub use node::*;

mod system;
pub use system::*;

mod metric;
pub use metric::*;

mod namespace;
pub use namespace::*;

mod network;
pub use network::*;

mod cargo;
pub use cargo::*;

mod cargo_replica;
pub(crate) use cargo_replica::*;

mod cargo_runtime;
pub(crate) use cargo_runtime::*;

mod cargo_runtime_error;
pub(crate) use cargo_runtime_error::*;

mod runtime_error;
pub(crate) use runtime_error::*;

mod distributed_mutex;
pub use distributed_mutex::*;

mod vm;
pub use vm::*;

mod operation;
pub(crate) use operation::*;
mod operation_owner;
pub(crate) use operation_owner::*;

mod qmp;
pub(crate) use qmp::*;

mod resize;
pub(crate) use resize::*;
mod resource;
pub use resource::*;

mod resource_kind;
pub use resource_kind::*;

mod secret;
pub use secret::*;

mod job;
pub use job::*;
mod job_run;
pub(crate) use job_run::*;
mod job_runtime;
pub(crate) use job_runtime::*;

mod spec;
pub use spec::*;

mod process;
pub use process::*;

mod event;
pub use event::*;

mod raw_emitter;
pub use raw_emitter::*;

mod task_manager;
pub use task_manager::*;

mod object_process_status;
pub use object_process_status::*;

pub type Pool = R2D2Pool<ConnectionManager<SqliteConnection>>;
pub type DBConn = PooledConnection<ConnectionManager<SqliteConnection>>;

pub enum ColumnType {
  Text,
  Json,
  Uuid,
  Timestamptz,
}

fn parse_date_string(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
  // Date-only filters denote midnight UTC. Timestamps must include an offset.
  if value.len() == 10 {
    return format!("{value}T00:00:00Z").parse().ok();
  }
  value.parse().ok()
}

/// SQLite LIKE folds ASCII case and has no default escape character.
/// Use case-sensitive GLOB with the LIKE syntax sent by CLI completion.
fn like_to_glob(pattern: &str) -> Option<String> {
  let mut glob = String::with_capacity(pattern.len());
  let mut chars = pattern.chars();
  while let Some(c) = chars.next() {
    let literal = match c {
      '%' => {
        glob.push('*');
        continue;
      }
      '_' => {
        glob.push('?');
        continue;
      }
      '\\' => chars.next()?,
      c => c,
    };
    match literal {
      '[' | '*' | '?' => glob.extend(['[', literal, ']']),
      '\0' => return None,
      c => glob.push(c),
    }
  }
  Some(glob)
}

impl ColumnType {
  /// Only column expressions from the repository's fixed map reach sql().
  /// Values are bound parameters, including JSONB and UUID blobs. A malformed
  /// value must never turn a filtered mutation into an unfiltered one.
  pub(crate) fn predicate<QS>(
    &self,
    name: &'static str,
    clause: nanocl_stubs::generic::GenericClause,
  ) -> Box<
    dyn diesel::BoxableExpression<
        QS,
        diesel::sqlite::Sqlite,
        SqlType = diesel::sql_types::Bool,
      >,
  > {
    use crate::utils::store::{json_contains, json_has_key};
    use diesel::{
      dsl::sql,
      prelude::*,
      sql_types::{Bool, Jsonb, Nullable, Text, TimestamptzSqlite},
    };
    use nanocl_stubs::generic::GenericClause::*;
    match self {
      Self::Text => {
        let column = sql::<Text>(name);
        match clause {
          Eq(v) => Box::new(column.eq(v)),
          Ne(v) => Box::new(column.ne(v)),
          Gt(v) => Box::new(column.gt(v)),
          Lt(v) => Box::new(column.lt(v)),
          Ge(v) => Box::new(column.ge(v)),
          Le(v) => Box::new(column.le(v)),
          Like(v) if let Some(pattern) = like_to_glob(&v) => {
            Box::new(sql::<Bool>(name).sql(" GLOB ").bind::<Text, _>(pattern))
          }
          NotLike(v) if let Some(pattern) = like_to_glob(&v) => Box::new(
            sql::<Bool>(name).sql(" NOT GLOB ").bind::<Text, _>(pattern),
          ),
          In(values) => Box::new(column.eq_any(values)),
          NotIn(values) => Box::new(column.ne_all(values)),
          IsNull => Box::new(column.is_null()),
          IsNotNull => Box::new(column.is_not_null()),
          _ => Box::new(sql::<Bool>("0=1")),
        }
      }
      Self::Json => {
        let column = sql::<Nullable<Jsonb>>(name);
        match clause {
          Contains(v) => Box::new(json_contains(column, v)),
          HasKey(key) => Box::new(json_has_key(column, key)),
          IsNull => Box::new(column.is_null()),
          IsNotNull => Box::new(column.is_not_null()),
          _ => Box::new(sql::<Bool>("0=1")),
        }
      }
      Self::Uuid => {
        let column = sql::<SqlUuid>(name);
        match clause {
          Eq(v) if let Ok(key) = v.parse() => Box::new(column.eq(DbUuid(key))),
          IsNull => Box::new(column.is_null()),
          IsNotNull => Box::new(column.is_not_null()),
          _ => Box::new(sql::<Bool>("0=1")),
        }
      }
      Self::Timestamptz => {
        let column = sql::<TimestamptzSqlite>(name);
        let dates = |items: &[String]| {
          items
            .iter()
            .map(|value| parse_date_string(value))
            .collect::<Option<Vec<_>>>()
        };
        match clause {
          IsNull => Box::new(column.is_null()),
          IsNotNull => Box::new(column.is_not_null()),
          Eq(v) if let Some(t) = parse_date_string(&v) => {
            Box::new(column.eq(t))
          }
          Ne(v) if let Some(t) = parse_date_string(&v) => {
            Box::new(column.ne(t))
          }
          Gt(v) if let Some(t) = parse_date_string(&v) => {
            Box::new(column.gt(t))
          }
          Lt(v) if let Some(t) = parse_date_string(&v) => {
            Box::new(column.lt(t))
          }
          Ge(v) if let Some(t) = parse_date_string(&v) => {
            Box::new(column.ge(t))
          }
          Le(v) if let Some(t) = parse_date_string(&v) => {
            Box::new(column.le(t))
          }
          In(values) if let Some(items) = dates(&values) => {
            Box::new(column.eq_any(items))
          }
          NotIn(values) if let Some(items) = dates(&values) => {
            Box::new(column.ne_all(items))
          }
          _ => Box::new(sql::<Bool>("0=1")),
        }
      }
    }
  }
}

#[macro_export]
macro_rules! gen_sql_multiple {
  ($query: expr, $filter: expr) => {
    let limit = $filter.limit.unwrap_or(100);
    let offset = $filter.offset.unwrap_or(0);
    $query = $query.limit(limit as i64).offset(offset as i64);
  };
}

#[macro_export]
macro_rules! gen_sql_query {
  ($query:expr, $filter:expr, $columns:expr) => {{
    let columns = &$columns;
    let conditions = $filter.r#where.to_owned().unwrap_or_default();
    let predicate = |key: &str, value| match columns.get(key) {
      Some((kind, name)) => kind.predicate(name, value),
      None => Box::new(diesel::dsl::sql::<diesel::sql_types::Bool>("0=1")),
    };
    for (key, value) in conditions.conditions {
      $query = $query.filter(predicate(&key, value));
    }
    for branch in conditions.or.unwrap_or_default() {
      let alternative = branch
        .into_iter()
        .map(|(key, value)| predicate(&key, value))
        .reduce(|left, right| Box::new(left.and(right)));
      if let Some(alternative) = alternative {
        $query = $query.or_filter(alternative);
      }
    }
    $query
  }};
}

#[macro_export]
macro_rules! gen_sql_order_by {
  ($query:expr, $orders:expr, $columns:expr) => {{
    for order in $orders {
      let words: Vec<_> = order.split_whitespace().collect();
      let column = words.first().unwrap_or(&"");
      let order = words.get(1).unwrap_or(&"");
      use std::str::FromStr;
      let Ok(order) = nanocl_stubs::generic::GenericOrder::from_str(order) else { continue };
      if let Some(s_column) = $columns.get(column) {
        match s_column.0 {
          ColumnType::Uuid => {
            let column =
              diesel::dsl::sql::<$crate::models::SqlUuid>(s_column.1);
            match order {
              nanocl_stubs::generic::GenericOrder::Asc => {
                $query = $query.order(column.asc());
              }
              nanocl_stubs::generic::GenericOrder::Desc => {
                $query = $query.order(column.desc());
              }
            }
          }
          ColumnType::Json => {
            let column =
              diesel::dsl::sql::<diesel::sql_types::Jsonb>(s_column.1);
            match order {
              nanocl_stubs::generic::GenericOrder::Asc => {
                $query = $query.order(column.asc());
              }
              nanocl_stubs::generic::GenericOrder::Desc => {
                $query = $query.order(column.desc());
              }
            }
          }
          ColumnType::Text => {
            let column =
              diesel::dsl::sql::<diesel::sql_types::Text>(s_column.1);
            match order {
              nanocl_stubs::generic::GenericOrder::Asc => {
                $query = $query.order(column.asc());
              }
              nanocl_stubs::generic::GenericOrder::Desc => {
                $query = $query.order(column.desc());
              }
            }
          }
          ColumnType::Timestamptz => {
            let column =
              diesel::dsl::sql::<diesel::sql_types::TimestamptzSqlite>(s_column.1);
            match order {
              nanocl_stubs::generic::GenericOrder::Asc => {
                $query = $query.order(column.asc());
              }
              nanocl_stubs::generic::GenericOrder::Desc => {
                $query = $query.order(column.desc());
              }
            }
          }
        }
      }
    }
    $query
  }};
}
