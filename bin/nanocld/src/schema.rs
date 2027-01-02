// SQLite schema. UUID blobs and UTC text use explicit Diesel types.

diesel::table! {
    use diesel::sql_types::*;
    use crate::models::SqlUuid;

    cargoes (key) {
        key -> Text,
        created_at -> TimestamptzSqlite,
        name -> Text,
        spec_key -> SqlUuid,
        status_key -> Text,
        namespace_name -> Text,
        incarnation_key -> SqlUuid,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::models::SqlUuid;

    cargo_replica_processes (key) {
        key -> SqlUuid,
        replica_key -> SqlUuid,
        process_key -> Nullable<Text>,
        container_name -> Text,
        role -> Text,
        essential -> Bool,
        created_at -> TimestamptzSqlite,
        updated_at -> TimestamptzSqlite,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::models::SqlUuid;

    cargo_replicas (key) {
        key -> SqlUuid,
        cargo_key -> Text,
        ordinal -> Integer,
        node_name -> Nullable<Text>,
        created_at -> TimestamptzSqlite,
        updated_at -> TimestamptzSqlite,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::models::SqlUuid;

    distributed_mutexes (key) {
        key -> SqlUuid,
        action -> Text,
        resource_kind -> Text,
        resource_key -> Text,
        node_key -> Text,
        acquired_by -> Text,
        acquired_at -> TimestamptzSqlite,
        expires_at -> TimestamptzSqlite,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::models::SqlUuid;

    events (key) {
        key -> SqlUuid,
        created_at -> TimestamptzSqlite,
        expires_at -> TimestamptzSqlite,
        reporting_node -> Text,
        reporting_controller -> Text,
        kind -> Text,
        action -> Text,
        reason -> Text,
        note -> Nullable<Text>,
        actor -> Nullable<Jsonb>,
        related -> Nullable<Jsonb>,
        metadata -> Nullable<Jsonb>,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::models::SqlUuid;

    jobs (key) {
        key -> Text,
        created_at -> TimestamptzSqlite,
        updated_at -> TimestamptzSqlite,
        status_key -> Text,
        spec_key -> SqlUuid,
        incarnation_key -> SqlUuid,
        current_run_key -> Nullable<SqlUuid>,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::models::SqlUuid;

    metrics (key) {
        key -> SqlUuid,
        created_at -> TimestamptzSqlite,
        expires_at -> TimestamptzSqlite,
        node_name -> Text,
        kind -> Text,
        data -> Jsonb,
        note -> Nullable<Text>,
    }
}

diesel::table! {
    namespaces (name) {
        name -> Text,
        created_at -> TimestamptzSqlite,
        metadata -> Nullable<Jsonb>,
    }
}

diesel::table! {
    networks (key) {
        key -> Text,
        created_at -> TimestamptzSqlite,
        updated_at -> TimestamptzSqlite,
        name -> Text,
        node_name -> Text,
        data -> Jsonb,
        metadata -> Nullable<Jsonb>,
    }
}

diesel::table! {
    nodes (name) {
        name -> Text,
        created_at -> TimestamptzSqlite,
        endpoint -> Text,
        version -> Text,
        metadata -> Nullable<Jsonb>,
    }
}

diesel::table! {
    object_process_statuses (key) {
        key -> Text,
        created_at -> TimestamptzSqlite,
        updated_at -> TimestamptzSqlite,
        wanted -> Text,
        prev_wanted -> Text,
        actual -> Text,
        prev_actual -> Text,
        health -> Text,
    }
}

diesel::table! {
    processes (key) {
        key -> Text,
        created_at -> TimestamptzSqlite,
        updated_at -> TimestamptzSqlite,
        name -> Text,
        kind -> Text,
        data -> Jsonb,
        node_name -> Text,
        kind_key -> Text,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::models::SqlUuid;

    resource_kinds (name) {
        name -> Text,
        created_at -> TimestamptzSqlite,
        spec_key -> SqlUuid,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::models::SqlUuid;

    resources (key) {
        key -> Text,
        created_at -> TimestamptzSqlite,
        kind -> Text,
        spec_key -> SqlUuid,
    }
}

diesel::table! {
    secrets (key) {
        key -> Text,
        created_at -> TimestamptzSqlite,
        updated_at -> TimestamptzSqlite,
        kind -> Text,
        immutable -> Bool,
        data -> Jsonb,
        metadata -> Nullable<Jsonb>,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::models::SqlUuid;

    specs (key) {
        key -> SqlUuid,
        created_at -> TimestamptzSqlite,
        kind_name -> Text,
        kind_key -> Text,
        version -> Text,
        data -> Jsonb,
        metadata -> Nullable<Jsonb>,
        incarnation_key -> Nullable<SqlUuid>,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::models::SqlUuid;

    resource_incarnations (key) {
        key -> SqlUuid,
        resource_kind -> Text,
        resource_key -> Text,
        created_at -> TimestamptzSqlite,
        deleted_at -> Nullable<TimestamptzSqlite>,
        current_operation_key -> Nullable<SqlUuid>,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::models::SqlUuid;

    operations (key) {
        key -> SqlUuid,
        incarnation_key -> SqlUuid,
        resource_kind -> Text,
        resource_key -> Text,
        action -> Text,
        spec_key -> SqlUuid,
        node_name -> Text,
        owner_boot_id -> Text,
        lock_device -> BigInt,
        lock_inode -> BigInt,
        accepted_at -> TimestamptzSqlite,
        completed_at -> Nullable<TimestamptzSqlite>,
        outcome -> Nullable<Text>,
        diagnostic -> Nullable<Jsonb>,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::models::SqlUuid;

    vms (key) {
        key -> Text,
        name -> Text,
        created_at -> TimestamptzSqlite,
        namespace_name -> Text,
        status_key -> Text,
        spec_key -> SqlUuid,
        incarnation_key -> SqlUuid,
    }
}

diesel::joinable!(cargoes -> namespaces (namespace_name));
diesel::joinable!(cargoes -> resource_incarnations (incarnation_key));
diesel::joinable!(cargoes -> object_process_statuses (status_key));
diesel::joinable!(cargoes -> specs (spec_key));
diesel::joinable!(cargo_replica_processes -> cargo_replicas (replica_key));
diesel::joinable!(cargo_replica_processes -> processes (process_key));
diesel::joinable!(cargo_replicas -> cargoes (cargo_key));
diesel::joinable!(cargo_replicas -> nodes (node_name));
diesel::joinable!(jobs -> object_process_statuses (status_key));
diesel::joinable!(jobs -> specs (spec_key));
diesel::joinable!(jobs -> resource_incarnations (incarnation_key));
diesel::joinable!(job_run_steps -> job_runs (run_key));
diesel::joinable!(job_runs -> operations (operation_key));
diesel::joinable!(job_runs -> specs (spec_key));
diesel::joinable!(job_runs -> resource_incarnations (incarnation_key));
diesel::joinable!(networks -> nodes (node_name));
diesel::joinable!(processes -> nodes (node_name));
diesel::joinable!(resource_kinds -> specs (spec_key));
diesel::joinable!(resources -> specs (spec_key));
diesel::joinable!(operations -> resource_incarnations (incarnation_key));
diesel::joinable!(operations -> specs (spec_key));
diesel::joinable!(specs -> resource_incarnations (incarnation_key));
diesel::joinable!(vms -> resource_incarnations (incarnation_key));
diesel::joinable!(vms -> namespaces (namespace_name));
diesel::joinable!(vms -> object_process_statuses (status_key));
diesel::joinable!(vms -> specs (spec_key));

diesel::allow_tables_to_appear_in_same_query!(
  cargoes,
  cargo_replica_processes,
  cargo_replicas,
  distributed_mutexes,
  events,
  jobs,
  job_runs,
  job_run_steps,
  metrics,
  namespaces,
  networks,
  nodes,
  object_process_statuses,
  processes,
  resource_kinds,
  resources,
  secrets,
  specs,
  operations,
  resource_incarnations,
  vms,
);

diesel::table! {
    use diesel::sql_types::*;
    use crate::models::SqlUuid;

    job_runs (key) {
        key -> SqlUuid,
        job_name -> Text,
        incarnation_key -> SqlUuid,
        spec_key -> SqlUuid,
        operation_key -> SqlUuid,
        accepted_at -> TimestamptzSqlite,
        started_at -> Nullable<TimestamptzSqlite>,
        finished_at -> Nullable<TimestamptzSqlite>,
        state -> Text,
        reason -> Nullable<Text>,
        cancellation_requested -> Bool,
    }
}

diesel::table! {
    use diesel::sql_types::*;
    use crate::models::SqlUuid;

    job_run_steps (run_key, step_index) {
        run_key -> SqlUuid,
        step_index -> Integer,
        container_id -> Nullable<Text>,
        state -> Text,
        started_at -> Nullable<TimestamptzSqlite>,
        finished_at -> Nullable<TimestamptzSqlite>,
        exit_code -> Nullable<BigInt>,
        error -> Nullable<Text>,
    }
}
