# Nanocl Daemon

The nanocl daemon is a Rest Api designed to be the entrypoint of a enduser.

## Local storage

The daemon bundles SQLite and applies embedded migrations on startup. It owns
`<state-dir>/store/nanocl.sqlite3` on a local filesystem. Keep the directory
private. It can contain secrets. Stop the daemon before copying the entire store
directory, including any write-ahead log. A running database file alone may
omit committed changes.

Use a fresh state directory for 0.20. There is no import from earlier releases.
For schema changes, update the migrations and `src/schema.rs` together. The
Diesel schema distinguishes UUID blobs, SQLite JSONB and UTC timestamps, which
cannot all be inferred from SQLite column declarations.

## Sources Structure

- `src/models` **Data structure** used for the project
- `src/repositories` SQLite queries and transactions
- `src/services` **CRUD** endpoints for the rest api
- `src/utils` **Utils** functions.

**CRUD**: Create, Read, Update, Delete
