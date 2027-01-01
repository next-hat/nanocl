use diesel::{
  deserialize::{self, FromSql, Queryable},
  serialize::{self, IsNull, Output, ToSql},
  sql_types::Nullable,
  sqlite::{Sqlite, SqliteValue},
};
use uuid::Uuid;

#[derive(
  Debug, Clone, Copy, diesel::sql_types::SqlType, diesel::query_builder::QueryId,
)]
#[diesel(sqlite_type(name = "Binary"))]
pub struct SqlUuid;

impl FromSql<SqlUuid, Sqlite> for Uuid {
  fn from_sql(mut value: SqliteValue<'_, '_, '_>) -> deserialize::Result<Self> {
    Ok(Uuid::from_slice(value.read_blob())?)
  }
}

impl ToSql<SqlUuid, Sqlite> for DbUuid {
  fn to_sql<'b>(
    &'b self,
    out: &mut Output<'b, '_, Sqlite>,
  ) -> serialize::Result {
    out.set_value(self.0.as_bytes().as_slice());
    Ok(IsNull::No)
  }
}

impl Queryable<SqlUuid, Sqlite> for Uuid {
  type Row = Self;
  fn build(row: Self::Row) -> deserialize::Result<Self> {
    Ok(row)
  }
}

/// SQLite stores UUIDs as 16 bytes. Keep UUIDs typed in models and at the API boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, diesel::AsExpression)]
#[diesel(sql_type = SqlUuid)]
pub struct DbUuid(pub Uuid);

impl From<Uuid> for DbUuid {
  fn from(value: Uuid) -> Self {
    Self(value)
  }
}

#[derive(Debug, diesel::AsExpression)]
#[diesel(sql_type = Nullable<SqlUuid>)]
pub struct OptionalUuid(Option<DbUuid>);

impl From<Option<Uuid>> for OptionalUuid {
  fn from(value: Option<Uuid>) -> Self {
    Self(value.map(DbUuid))
  }
}

impl ToSql<Nullable<SqlUuid>, Sqlite> for OptionalUuid {
  fn to_sql<'b>(
    &'b self,
    out: &mut Output<'b, '_, Sqlite>,
  ) -> serialize::Result {
    <Option<DbUuid> as ToSql<Nullable<SqlUuid>, Sqlite>>::to_sql(&self.0, out)
  }
}

#[derive(Debug)]
pub(crate) struct SqliteSettings;

#[derive(diesel::QueryableByName)]
pub(crate) struct JournalMode {
  #[diesel(sql_type = diesel::sql_types::Text)]
  pub journal_mode: String,
}
