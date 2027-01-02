-- Fresh installations only. UUIDs are 16-byte blobs, JSONB uses the SQLite binary format.
-- Diesel stores timestamps as UTC text with a +00:00 offset.

CREATE TABLE namespaces (
  name TEXT NOT NULL PRIMARY KEY,
  created_at TEXT NOT NULL,
  metadata JSONB CHECK (json_valid(metadata, 8))
);
CREATE INDEX namespaces_created_at ON namespaces (created_at);

CREATE TABLE nodes (
  name TEXT NOT NULL PRIMARY KEY,
  created_at TEXT NOT NULL,
  endpoint TEXT NOT NULL,
  version TEXT NOT NULL,
  metadata JSONB CHECK (json_valid(metadata, 8))
);
CREATE INDEX nodes_created_at ON nodes (created_at);

CREATE TABLE networks (
  key TEXT NOT NULL PRIMARY KEY,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  name TEXT NOT NULL,
  node_name TEXT NOT NULL REFERENCES nodes(name) ON DELETE CASCADE,
  data JSONB NOT NULL CHECK (json_valid(data, 8)),
  metadata JSONB CHECK (json_valid(metadata, 8)),
  UNIQUE (node_name, name)
);
CREATE INDEX networks_created_at ON networks (created_at);

CREATE TABLE object_process_statuses (
  key TEXT NOT NULL PRIMARY KEY,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  wanted TEXT NOT NULL,
  prev_wanted TEXT NOT NULL,
  actual TEXT NOT NULL,
  prev_actual TEXT NOT NULL,
  health TEXT NOT NULL DEFAULT 'unknown'
);

CREATE TABLE resource_incarnations (
  key BLOB NOT NULL PRIMARY KEY CHECK (typeof(key) = 'blob' AND length(key) = 16),
  resource_kind TEXT NOT NULL,
  resource_key TEXT NOT NULL,
  created_at TEXT NOT NULL,
  deleted_at TEXT,
  current_operation_key BLOB
    CHECK (current_operation_key IS NULL OR (typeof(current_operation_key) = 'blob' AND length(current_operation_key) = 16)),
  FOREIGN KEY (key, current_operation_key) REFERENCES operations (incarnation_key, key) ON DELETE RESTRICT
);
CREATE UNIQUE INDEX resource_incarnations_live
  ON resource_incarnations (resource_kind, resource_key) WHERE deleted_at IS NULL;

CREATE TABLE specs (
  key BLOB NOT NULL PRIMARY KEY CHECK (typeof(key) = 'blob' AND length(key) = 16),
  created_at TEXT NOT NULL,
  kind_name TEXT NOT NULL,
  kind_key TEXT NOT NULL,
  version TEXT NOT NULL,
  data JSONB NOT NULL CHECK (json_valid(data, 8)),
  metadata JSONB CHECK (json_valid(metadata, 8)),
  incarnation_key BLOB REFERENCES resource_incarnations (key) ON DELETE RESTRICT
    CHECK (incarnation_key IS NULL OR (typeof(incarnation_key) = 'blob' AND length(incarnation_key) = 16))
);
CREATE INDEX specs_kind_name
  ON specs (kind_name, kind_key, created_at DESC, key DESC);
CREATE INDEX specs_incarnation_key ON specs (incarnation_key, created_at);

CREATE TABLE operations (
  key BLOB NOT NULL PRIMARY KEY CHECK (typeof(key) = 'blob' AND length(key) = 16),
  incarnation_key BLOB NOT NULL
    REFERENCES resource_incarnations(key) ON DELETE RESTRICT
    CHECK (typeof(incarnation_key) = 'blob' AND length(incarnation_key) = 16),
  resource_kind TEXT NOT NULL,
  resource_key TEXT NOT NULL,
  action TEXT NOT NULL,
  spec_key BLOB NOT NULL
    REFERENCES specs(key) ON DELETE RESTRICT
    CHECK (typeof(spec_key) = 'blob' AND length(spec_key) = 16),
  node_name TEXT NOT NULL,
  owner_boot_id TEXT NOT NULL,
  lock_device BIGINT NOT NULL,
  lock_inode BIGINT NOT NULL,
  accepted_at TEXT NOT NULL,
  completed_at TEXT,
  outcome TEXT CHECK (outcome IN ('completed', 'failed', 'interrupted')),
  diagnostic JSONB CHECK (json_valid(diagnostic, 8)),
  UNIQUE (incarnation_key, key),
  CHECK ((outcome IS NULL) = (completed_at IS NULL))
);
CREATE INDEX operations_resource_kind
  ON operations (resource_kind, incarnation_key, accepted_at, key);
CREATE INDEX operations_spec_key ON operations (spec_key);
CREATE UNIQUE INDEX operations_pending
  ON operations (incarnation_key) WHERE outcome IS NULL;
CREATE INDEX operations_pending_node
  ON operations (resource_kind, node_name, key) WHERE outcome IS NULL;

CREATE TABLE resource_kinds (
  name TEXT NOT NULL PRIMARY KEY,
  created_at TEXT NOT NULL,
  spec_key BLOB NOT NULL
    REFERENCES specs(key)
    CHECK (typeof(spec_key) = 'blob' AND length(spec_key) = 16)
);
CREATE INDEX resource_kinds_spec_key ON resource_kinds (spec_key);

CREATE TABLE resources (
  key TEXT NOT NULL PRIMARY KEY,
  created_at TEXT NOT NULL,
  kind TEXT NOT NULL,
  spec_key BLOB NOT NULL
    REFERENCES specs(key)
    CHECK (typeof(spec_key) = 'blob' AND length(spec_key) = 16)
);
CREATE INDEX resources_kind ON resources (kind, created_at);
CREATE INDEX resources_spec_key ON resources (spec_key);

CREATE TABLE secrets (
  key TEXT NOT NULL PRIMARY KEY,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  kind TEXT NOT NULL,
  immutable BOOLEAN NOT NULL DEFAULT FALSE CHECK (immutable IN (0, 1)),
  data JSONB NOT NULL CHECK (json_valid(data, 8)),
  metadata JSONB CHECK (json_valid(metadata, 8))
);
CREATE INDEX secrets_kind ON secrets (kind, created_at);

CREATE TABLE processes (
  key TEXT NOT NULL PRIMARY KEY,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  name TEXT NOT NULL,
  kind TEXT NOT NULL,
  data JSONB NOT NULL CHECK (json_valid(data, 8)),
  node_name TEXT NOT NULL REFERENCES nodes(name),
  kind_key TEXT NOT NULL
);
CREATE INDEX processes_kind ON processes (kind, kind_key, node_name);
CREATE INDEX processes_node_name ON processes (node_name, created_at);
CREATE INDEX processes_name ON processes (name);

CREATE TABLE cargoes (
  key TEXT NOT NULL PRIMARY KEY,
  created_at TEXT NOT NULL,
  name TEXT NOT NULL,
  spec_key BLOB NOT NULL
    REFERENCES specs(key)
    CHECK (typeof(spec_key) = 'blob' AND length(spec_key) = 16),
  status_key TEXT NOT NULL REFERENCES object_process_statuses(key),
  namespace_name TEXT NOT NULL REFERENCES namespaces(name),
  incarnation_key BLOB NOT NULL
    REFERENCES resource_incarnations(key) ON DELETE RESTRICT
    CHECK (typeof(incarnation_key) = 'blob' AND length(incarnation_key) = 16)
);
CREATE INDEX cargoes_namespace_name ON cargoes (namespace_name, created_at);
CREATE INDEX cargoes_spec_key ON cargoes (spec_key);

CREATE TABLE cargo_replicas (
  key BLOB NOT NULL PRIMARY KEY CHECK (typeof(key) = 'blob' AND length(key) = 16),
  cargo_key TEXT NOT NULL REFERENCES cargoes(key) ON DELETE CASCADE,
  ordinal INTEGER NOT NULL,
  node_name TEXT REFERENCES nodes(name) ON DELETE SET NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  CONSTRAINT cargo_replicas_cargo_key_ordinal_unique
    UNIQUE (cargo_key, ordinal),
  CONSTRAINT cargo_replicas_ordinal_nonnegative
    CHECK (ordinal >= 0)
);
CREATE INDEX cargo_replicas_node_name ON cargo_replicas (node_name);

CREATE TABLE cargo_replica_processes (
  key BLOB NOT NULL PRIMARY KEY CHECK (typeof(key) = 'blob' AND length(key) = 16),
  replica_key BLOB NOT NULL CHECK (typeof(replica_key) = 'blob' AND length(replica_key) = 16)
    REFERENCES cargo_replicas(key) ON DELETE CASCADE,
  process_key TEXT
    REFERENCES processes(key) ON DELETE SET NULL,
  container_name TEXT NOT NULL,
  role TEXT NOT NULL,
  essential BOOLEAN NOT NULL CHECK (essential IN (0, 1)),
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  CONSTRAINT cargo_replica_processes_identity_unique
    UNIQUE (replica_key, role, container_name),
  CONSTRAINT cargo_replica_processes_role_valid
    CHECK (role IN ('sandbox', 'init', 'app')),
  CONSTRAINT cargo_replica_processes_role_essential
    CHECK (role = 'app' OR essential),
  CONSTRAINT cargo_replica_processes_sandbox_name
    CHECK (
      (role = 'sandbox' AND container_name = '_sandbox')
      OR
      (role <> 'sandbox' AND container_name <> '_sandbox')
    )
);
CREATE INDEX cargo_replica_processes_replica_key
  ON cargo_replica_processes (replica_key, container_name);
CREATE UNIQUE INDEX cargo_replica_processes_process
  ON cargo_replica_processes (process_key) WHERE process_key IS NOT NULL;

CREATE TABLE vms (
  key TEXT NOT NULL PRIMARY KEY,
  name TEXT NOT NULL,
  created_at TEXT NOT NULL,
  namespace_name TEXT NOT NULL REFERENCES namespaces(name),
  status_key TEXT NOT NULL REFERENCES object_process_statuses(key),
  spec_key BLOB NOT NULL
    REFERENCES specs(key)
    CHECK (typeof(spec_key) = 'blob' AND length(spec_key) = 16),
  incarnation_key BLOB NOT NULL
    REFERENCES resource_incarnations(key) ON DELETE RESTRICT
    CHECK (typeof(incarnation_key) = 'blob' AND length(incarnation_key) = 16)
);
CREATE INDEX vms_namespace_name ON vms (namespace_name, created_at);
CREATE INDEX vms_spec_key ON vms (spec_key);

CREATE TABLE job_runs (
  key BLOB NOT NULL PRIMARY KEY CHECK (typeof(key) = 'blob' AND length(key) = 16),
  job_name TEXT NOT NULL,
  incarnation_key BLOB NOT NULL
    REFERENCES resource_incarnations(key) ON DELETE RESTRICT
    CHECK (typeof(incarnation_key) = 'blob' AND length(incarnation_key) = 16),
  spec_key BLOB NOT NULL
    REFERENCES specs(key) ON DELETE RESTRICT
    CHECK (typeof(spec_key) = 'blob' AND length(spec_key) = 16),
  operation_key BLOB NOT NULL UNIQUE
    REFERENCES operations(key) ON DELETE RESTRICT
    CHECK (typeof(operation_key) = 'blob' AND length(operation_key) = 16),
  accepted_at TEXT NOT NULL,
  started_at TEXT,
  finished_at TEXT,
  state TEXT NOT NULL CHECK (state IN ('Pending', 'Running', 'Stopping', 'Succeeded', 'Failed', 'Interrupted', 'Unknown')),
  reason TEXT,
  cancellation_requested BOOLEAN NOT NULL DEFAULT FALSE CHECK (cancellation_requested IN (0, 1)),
  UNIQUE (incarnation_key, key),
  CHECK ((finished_at IS NOT NULL) = (state IN ('Succeeded', 'Failed', 'Interrupted')))
);
CREATE INDEX job_runs_job_name ON job_runs (job_name, accepted_at DESC, key DESC);
CREATE INDEX job_runs_spec_key ON job_runs (spec_key);
CREATE UNIQUE INDEX job_runs_active
  ON job_runs (incarnation_key) WHERE finished_at IS NULL;

CREATE TABLE job_run_steps (
  run_key BLOB NOT NULL
    REFERENCES job_runs(key) ON DELETE RESTRICT
    CHECK (typeof(run_key) = 'blob' AND length(run_key) = 16),
  step_index INTEGER NOT NULL CHECK (step_index >= 0),
  container_id TEXT UNIQUE,
  state TEXT NOT NULL CHECK (state IN ('Pending', 'Creating', 'Running', 'Succeeded', 'Failed', 'Interrupted', 'Unknown', 'Skipped')),
  started_at TEXT,
  finished_at TEXT,
  exit_code BIGINT,
  error TEXT,
  PRIMARY KEY (run_key, step_index),
  CHECK (state <> 'Succeeded' OR (exit_code IS NOT NULL AND exit_code = 0)),
  CHECK (state NOT IN ('Pending', 'Creating', 'Skipped') OR exit_code IS NULL)
);

CREATE TABLE jobs (
  key TEXT NOT NULL PRIMARY KEY,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  status_key TEXT NOT NULL REFERENCES object_process_statuses(key),
  spec_key BLOB NOT NULL
    REFERENCES specs(key) ON DELETE RESTRICT
    CHECK (typeof(spec_key) = 'blob' AND length(spec_key) = 16),
  incarnation_key BLOB NOT NULL
    REFERENCES resource_incarnations(key) ON DELETE RESTRICT
    CHECK (typeof(incarnation_key) = 'blob' AND length(incarnation_key) = 16),
  current_run_key BLOB
    CHECK (current_run_key IS NULL OR (typeof(current_run_key) = 'blob' AND length(current_run_key) = 16)),
  FOREIGN KEY (incarnation_key, current_run_key) REFERENCES job_runs (incarnation_key, key) ON DELETE RESTRICT
);
CREATE INDEX jobs_created_at ON jobs (created_at);
CREATE INDEX jobs_spec_key ON jobs (spec_key);

CREATE TABLE distributed_mutexes (
  key BLOB NOT NULL PRIMARY KEY CHECK (typeof(key) = 'blob' AND length(key) = 16),
  action TEXT NOT NULL,
  resource_kind TEXT NOT NULL,
  resource_key TEXT NOT NULL,
  node_key TEXT NOT NULL,
  acquired_by TEXT NOT NULL,
  acquired_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  UNIQUE (resource_kind, resource_key)
);
CREATE INDEX distributed_mutexes_expires_at ON distributed_mutexes (expires_at);
CREATE INDEX distributed_mutexes_node_key ON distributed_mutexes (node_key);

CREATE TABLE events (
  key BLOB NOT NULL PRIMARY KEY CHECK (typeof(key) = 'blob' AND length(key) = 16),
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  reporting_node TEXT NOT NULL,
  reporting_controller TEXT NOT NULL,
  kind TEXT NOT NULL,
  action TEXT NOT NULL,
  reason TEXT NOT NULL,
  note TEXT,
  actor JSONB CHECK (json_valid(actor, 8)),
  related JSONB CHECK (json_valid(related, 8)),
  metadata JSONB CHECK (json_valid(metadata, 8))
);
CREATE INDEX events_created_at ON events (created_at DESC);
CREATE INDEX events_expires_at ON events (expires_at);
CREATE INDEX events_kind ON events (kind, created_at DESC);
CREATE INDEX events_action ON events (action, created_at DESC);

CREATE TABLE metrics (
  key BLOB NOT NULL PRIMARY KEY CHECK (typeof(key) = 'blob' AND length(key) = 16),
  created_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  node_name TEXT NOT NULL,
  kind TEXT NOT NULL,
  data JSONB NOT NULL CHECK (json_valid(data, 8)),
  note TEXT
);
CREATE INDEX metrics_node_name
  ON metrics (node_name, kind, created_at DESC, key DESC);
CREATE INDEX metrics_expires_at ON metrics (expires_at);
CREATE INDEX metrics_created_at ON metrics (created_at DESC);
