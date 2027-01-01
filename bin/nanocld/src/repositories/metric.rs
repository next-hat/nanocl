use diesel::{prelude::*, sql_query};
use nanocl_error::io::{IoError, IoResult};
use nanocl_stubs::generic::{GenericClause, GenericFilter};

use crate::{
  gen_sql_multiple, gen_sql_order_by, gen_sql_query,
  models::{
    BalanceWeights, CapacityQuery, ColumnType, MetricDb, MetricNodeDb, NodeDb,
    Pool,
  },
  schema::metrics,
};

use super::generic::*;

impl RepositoryBase for MetricDb {
  fn get_columns<'a>()
  -> std::collections::HashMap<&'a str, (ColumnType, &'a str)> {
    std::collections::HashMap::from([
      ("key", (ColumnType::Uuid, "metrics.key")),
      ("node_name", (ColumnType::Text, "metrics.node_name")),
      ("kind", (ColumnType::Text, "metrics.kind")),
      ("data", (ColumnType::Json, "metrics.data")),
      (
        "created_at",
        (ColumnType::Timestamptz, "metrics.created_at"),
      ),
    ])
  }
}

impl RepositoryCreate for MetricDb {}

impl RepositoryReadBy for MetricDb {
  type Output = MetricDb;

  fn get_pk() -> &'static str {
    "key"
  }

  fn gen_read_query(
    filter: &GenericFilter,
    is_multiple: bool,
  ) -> impl diesel::query_dsl::methods::LoadQuery<
    'static,
    diesel::SqliteConnection,
    Self::Output,
  > {
    let mut query = metrics::table.into_boxed();
    let columns = Self::get_columns();
    query = gen_sql_query!(query, filter, columns);
    if let Some(orders) = &filter.order_by {
      query = gen_sql_order_by!(query, orders, columns);
    } else {
      query = query.order(metrics::created_at.desc());
    }
    if is_multiple {
      gen_sql_multiple!(query, filter);
    }
    query
  }
}

impl RepositoryCountBy for MetricDb {
  fn gen_count_query(
    filter: &GenericFilter,
  ) -> impl diesel::query_dsl::LoadQuery<'static, diesel::SqliteConnection, i64>
  {
    let mut query = metrics::table.into_boxed();
    let columns = Self::get_columns();
    gen_sql_query!(query, filter, columns).count()
  }
}

fn capacity_node_filter(names: &[String]) -> GenericFilter {
  GenericFilter::new()
    .r#where("name", GenericClause::In(names.to_vec()))
    .limit(names.len())
}

fn order_capacity_nodes(names: Vec<String>, nodes: Vec<NodeDb>) -> Vec<NodeDb> {
  let mut by_name = nodes
    .into_iter()
    .map(|node| (node.name.clone(), node))
    .collect::<std::collections::HashMap<_, _>>();
  names
    .into_iter()
    .filter_map(|name| by_name.remove(&name))
    .collect()
}

async fn hydrate_capacity_nodes(
  selected: Vec<MetricNodeDb>,
  pool: &Pool,
) -> IoResult<Vec<NodeDb>> {
  if selected.is_empty() {
    return Ok(Vec::new());
  }
  let names = selected
    .into_iter()
    .map(|node| node.node_name)
    .collect::<Vec<_>>();
  let nodes = NodeDb::read_by(&capacity_node_filter(&names), pool).await?;
  Ok(order_capacity_nodes(names, nodes))
}

fn matches_constraint(
  metadata: Option<&serde_json::Value>,
  (path, expected): &(Vec<String>, String),
) -> bool {
  use serde_json::Value;
  let Some(value) = path.iter().fold(metadata, |value, segment| {
    value.and_then(|v| match v {
      Value::Array(values) => values.get(segment.parse::<usize>().ok()?),
      _ => v.get(segment),
    })
  }) else {
    return false;
  };
  match value {
    Value::String(s) => s == expected,
    Value::Array(items) => items.iter().any(|v| v.as_str() == Some(expected)),
    Value::Object(object) => object.contains_key(expected),
    Value::Number(number) => number.to_string() == *expected,
    Value::Bool(flag) => flag.to_string() == *expected,
    Value::Null => false,
  }
}

/// Compare the authored decimal threshold without extending f32 rounding
/// (for example 0.7f32 is slightly less than a measured 70%).
fn cap(value: f32) -> f64 {
  value.to_string().parse().unwrap_or(f64::from(value))
}

fn capacity_score(
  sample: &MetricNodeDb,
  query: &CapacityQuery,
  weights: Option<&BalanceWeights>,
) -> Option<(f64, f64)> {
  let matches =
    |constraint| matches_constraint(sample.metadata.as_ref(), constraint);
  if !query.require_constraints_eq.iter().all(matches)
    || query.require_constraints_ne.iter().any(matches)
  {
    return None;
  }
  let data = &sample.data;
  let cpus = data["Cpus"].as_array()?;
  let cores = cpus.len() as f64;
  let used = cpus
    .iter()
    .try_fold(0.0, |sum, cpu| Some(sum + cpu["Usage"].as_f64()?))?;
  let cpu = used / (cores * 100.0);
  let required = query.cpu_cores_required.unwrap_or_default() as f64;
  if !cpu.is_finite()
    || !(0.0..=1.0).contains(&cpu)
    || cpu > (cores - required) / cores
    || query.cpu_utilization_cap.is_some_and(|max| cpu > cap(max))
  {
    return None;
  }
  let total = data["Memory"]["Total"].as_u64()?;
  let used = data["Memory"]["Used"].as_u64()?;
  if total == 0
    || total.checked_sub(used)?
      < query.mem_bytes_required.unwrap_or_default() as u64
  {
    return None;
  }
  let memory = used as f64 / total as f64;
  if query
    .mem_utilization_cap
    .is_some_and(|max| memory > cap(max))
  {
    return None;
  }
  if let Some(required) = query.storage_bytes_required {
    let available = data["Disks"]
      .as_array()?
      .iter()
      .try_fold(0u64, |sum, disk| {
        Some(sum.saturating_add(disk["AvailableSpace"].as_u64()?))
      })?;
    if available < required as u64 {
      return None;
    }
  }
  let score = weights.map_or(cpu, |w| {
    cpu * f64::from(w.cpu_weight) + memory * f64::from(w.mem_weight)
  });
  Some((score, cpu))
}

impl MetricDb {
  pub async fn select_nodes_for_capacity_balanced(
    query: &CapacityQuery,
    pool: &Pool,
  ) -> IoResult<Vec<NodeDb>> {
    let weights = query.weights.clone().unwrap_or(BalanceWeights {
      cpu_weight: 0.6,
      mem_weight: 0.4,
    });
    Self::select_nodes(query, pool, Some(weights)).await
  }

  pub async fn select_nodes_for_capacity(
    query: &CapacityQuery,
    pool: &Pool,
  ) -> IoResult<Vec<NodeDb>> {
    Self::select_nodes(query, pool, None).await
  }

  async fn select_nodes(
    query: &CapacityQuery,
    pool: &Pool,
    weights: Option<BalanceWeights>,
  ) -> IoResult<Vec<NodeDb>> {
    let query = query.clone();
    let selected = super::operation::run_query_owned(pool, (), move |conn| {
      use diesel::sql_types::{Nullable, TimestamptzSqlite};
      let cutoff = query
        .recency_seconds
        .map(|seconds| {
          chrono::Duration::try_seconds(seconds)
            .and_then(|duration| {
              chrono::Utc::now().checked_sub_signed(duration)
            })
            .ok_or_else(|| {
              IoError::invalid_data("Node metrics", "Invalid recency window")
            })
        })
        .transpose()?;
      // The composite index resolves one sample per node, regardless of retention.
      let samples = sql_query(
        "SELECT n.name AS node_name, n.metadata, m.data
         FROM nodes n JOIN metrics m ON m.key = (
           SELECT key FROM metrics
           WHERE node_name = n.name AND kind = 'nanocl.io/metrs'
           ORDER BY created_at DESC, key DESC LIMIT 1
         )
         WHERE (?1 IS NULL OR m.created_at >= ?1)",
      )
      .bind::<Nullable<TimestamptzSqlite>, _>(cutoff)
      .load::<MetricNodeDb>(conn)
      .map_err(Self::map_err)?;
      let mut ranked = samples
        .into_iter()
        .filter_map(|sample| {
          let score = capacity_score(&sample, &query, weights.as_ref())?;
          Some((score, sample))
        })
        .collect::<Vec<_>>();
      ranked.sort_by(|((score_a, cpu_a), a), ((score_b, cpu_b), b)| {
        score_a
          .total_cmp(score_b)
          .then_with(|| cpu_a.total_cmp(cpu_b))
          .then_with(|| a.node_name.cmp(&b.node_name))
      });
      Ok(
        ranked
          .into_iter()
          .take(query.limit)
          .map(|(_, node)| node)
          .collect(),
      )
    })
    .await?;
    hydrate_capacity_nodes(selected, pool).await
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn node(name: &str, created_at: chrono::DateTime<chrono::Utc>) -> NodeDb {
    NodeDb {
      name: name.to_owned(),
      created_at,
      endpoint: "http://127.0.0.1:0".to_owned(),
      version: crate::vars::VERSION.to_owned(),
      metadata: None,
    }
  }

  #[test]
  fn capacity_hydration_uses_supported_name_and_complete_selection_limit() {
    let names = (0..103).map(|i| format!("node-{i}")).collect::<Vec<_>>();
    let filter = capacity_node_filter(&names);
    assert_eq!(filter.limit, Some(103));
    // Exercise the same Diesel macros and accepted column map as NodeDb reads.
    let mut query = crate::schema::nodes::table.into_boxed();
    query = gen_sql_query!(query, &filter, NodeDb::get_columns());
    gen_sql_multiple!(query, &filter);
    let sql =
      diesel::debug_query::<diesel::sqlite::Sqlite, _>(&query).to_string();
    assert!(sql.contains("WHERE (nodes.name IN ("), "{sql}");
    assert!(sql.contains("LIMIT ? OFFSET ?"), "{sql}");
    assert!(sql.ends_with(", 103, 0]"), "{sql}");
    let conditions = filter.r#where.unwrap().conditions;
    assert_eq!(conditions.len(), 1);
    assert!(NodeDb::get_columns().contains_key("name"));
    assert!(
      matches!(conditions.get("name"), Some(GenericClause::In(selected)) if selected == &names)
    );
  }

  #[test]
  fn capacity_hydration_preserves_ranking_and_never_substitutes_nodes() {
    let now = chrono::Utc::now();
    let selected = vec![
      "older-low-load".to_owned(),
      "missing".to_owned(),
      "newer-high-load".to_owned(),
    ];
    let nodes = vec![
      node("ineligible", now),
      node("newer-high-load", now),
      node("older-low-load", now - chrono::Duration::hours(1)),
    ];
    let ordered = order_capacity_nodes(selected, nodes);
    assert_eq!(
      ordered
        .iter()
        .map(|node| node.name.as_str())
        .collect::<Vec<_>>(),
      vec!["older-low-load", "newer-high-load"]
    );
    assert!(order_capacity_nodes(Vec::new(), ordered).is_empty());
  }

  fn capacity_query(group: &str, limit: usize) -> CapacityQuery {
    CapacityQuery {
      cpu_cores_required: None,
      mem_bytes_required: None,
      storage_bytes_required: None,
      cpu_utilization_cap: None,
      mem_utilization_cap: None,
      recency_seconds: Some(300),
      limit,
      weights: None,
      require_constraints_eq: vec![(
        vec!["capacity_test".to_owned()],
        group.to_owned(),
      )],
      require_constraints_ne: Vec::new(),
    }
  }

  #[test]
  fn capacity_score_enforces_cpu_memory_disk_and_metadata_together() {
    use serde_json::json;
    let mut sample = MetricNodeDb {
      node_name: "a".into(),
      metadata: Some(json!({
        "capacity_test": "group",
        "labels": {"regions": ["eu", "ap"], "ssd": true},
      })),
      data: json!({
        "Cpus": [{"Usage": 100}, {"Usage": 100}, {"Usage": 0}],
        "Memory": {"Total": 100, "Used": 70},
        "Disks": [{"AvailableSpace": 40}, {"AvailableSpace": 60}],
      }),
    };
    let mut query = capacity_query("group", 1);
    query.cpu_cores_required = Some(1);
    query.mem_bytes_required = Some(30);
    query.storage_bytes_required = Some(100);
    query.mem_utilization_cap = Some(0.7);
    query
      .require_constraints_eq
      .push((vec!["labels".into(), "regions".into()], "eu".into()));
    query
      .require_constraints_ne
      .push((vec!["labels".into(), "ssd".into()], "false".into()));
    let weights = BalanceWeights {
      cpu_weight: 0.5,
      mem_weight: 0.5,
    };
    let (weighted, cpu) =
      capacity_score(&sample, &query, Some(&weights)).unwrap();
    assert_eq!(cpu, 2.0 / 3.0);
    assert_eq!(weighted, (cpu + 0.7) / 2.0);
    for rejected in [
      CapacityQuery {
        cpu_cores_required: Some(2),
        ..query.clone()
      },
      CapacityQuery {
        mem_bytes_required: Some(31),
        ..query.clone()
      },
      CapacityQuery {
        storage_bytes_required: Some(101),
        ..query.clone()
      },
      CapacityQuery {
        mem_utilization_cap: Some(0.69),
        ..query.clone()
      },
      CapacityQuery {
        require_constraints_ne: query.require_constraints_eq.clone(),
        ..query.clone()
      },
    ] {
      assert!(capacity_score(&sample, &rejected, None).is_none());
    }
    sample.metadata = None;
    assert!(capacity_score(&sample, &query, None).is_none());
  }

  #[test]
  fn capacity_score_keeps_exact_decimal_thresholds_and_rejects_missing_samples()
  {
    use serde_json::json;
    let mut query = capacity_query("group", 1);
    query.cpu_utilization_cap = Some(0.7);
    let mut sample = MetricNodeDb {
      node_name: "a".into(),
      metadata: Some(json!({"capacity_test": "group"})),
      data: json!({"Memory": {"Total": 100, "Used": 0}}),
    };
    assert!(capacity_score(&sample, &query, None).is_none());
    sample.data["Cpus"] = json!([{"Usage": 50}, {"Usage": 90}]);
    assert_eq!(capacity_score(&sample, &query, None), Some((0.7, 0.7)));
    sample.data["Cpus"][1]["Usage"] = json!(90.000004);
    assert!(capacity_score(&sample, &query, None).is_none());
  }

  async fn selected_names(
    query: &CapacityQuery,
    pool: &Pool,
    balanced: bool,
  ) -> Vec<String> {
    let nodes = if balanced {
      MetricDb::select_nodes_for_capacity_balanced(query, pool).await
    } else {
      MetricDb::select_nodes_for_capacity(query, pool).await
    }
    .unwrap();
    nodes.into_iter().map(|node| node.name).collect()
  }

  async fn insert_cpu_fixture(
    name: &str,
    group: &str,
    cpu_percentages: &[f64],
    memory_used: u64,
    pool: &Pool,
  ) {
    let mut record = node(name, chrono::Utc::now());
    record.metadata = Some(serde_json::json!({ "capacity_test": group }));
    NodeDb::create_from(record, pool).await.unwrap();
    let cpus = cpu_percentages
      .iter()
      .map(|usage| serde_json::json!({ "Usage": usage }))
      .collect::<Vec<_>>();
    MetricDb::create_from(
      &crate::models::MetricNodePartial {
        node_name: name.to_owned(),
        kind: "nanocl.io/metrs".to_owned(),
        data: serde_json::json!({
          "Cpus": cpus,
          "Memory": { "Total": 100, "Used": memory_used },
          "Disks": [],
        }),
        note: None,
      },
      pool,
    )
    .await
    .unwrap();
  }

  async fn delete_fixtures(names: Vec<String>, pool: &Pool) {
    use crate::repositories::operation::run_query_owned;
    use crate::schema::nodes;

    run_query_owned(pool, (), move |conn| {
      diesel::delete(metrics::table.filter(metrics::node_name.eq_any(&names)))
        .execute(conn)
        .map_err(MetricDb::map_err)?;
      diesel::delete(nodes::table.filter(nodes::name.eq_any(names)))
        .execute(conn)
        .map_err(NodeDb::map_err)?;
      Ok(())
    })
    .await
    .unwrap();
  }

  #[ntex::test]
  async fn capacity_selection_applies_cpu_headroom_and_caps_to_percentages() {
    let system = crate::utils::tests::gen_default_test_system().await;
    let pool = &system.state.inner.pool;
    let mut inserted = Vec::new();
    for (cpus, cores, cap, eligible) in [
      (&[20.0; 8][..], Some(6), None, true),
      (&[20.0; 8], Some(7), None, false),
      (&[80.0; 8], Some(1), None, true),
      (&[80.0; 8], Some(2), None, false),
      (&[80.0; 5], Some(1), None, true),
      (&[100.0; 8], Some(1), None, false),
      (&[0.0; 8], Some(8), None, true),
      (&[0.5; 8], Some(7), None, true),
      (&[0.0, 100.0], Some(1), None, true),
      (&[0.0, 100.0], Some(2), None, false),
      (&[100.0, 100.0, 0.0], Some(1), None, true),
      (&[50.0; 8], None, Some(0.5), true),
      (&[50.0, 50.000004], None, Some(0.5), false),
      (&[50.1; 8], None, Some(0.5), false),
      (&[69.9; 8], None, Some(0.7), true),
      (&[70.0; 8], None, Some(0.7), true),
      (&[70.1; 8], None, Some(0.7), false),
      (&[89.9; 8], None, Some(0.9), true),
      (&[90.0; 8], None, Some(0.9), true),
      (&[90.1; 8], None, Some(0.9), false),
      (&[0.0; 8], None, Some(0.0), true),
      (&[0.5; 8], None, Some(0.0), false),
      (&[100.0; 8], None, Some(1.0), true),
      (&[0.5; 8], None, Some(0.01), true),
      (&[1.0; 8], None, Some(0.01), true),
      (&[0.5; 8], None, Some(0.001), false),
    ] {
      let name = format!("capacity-{}", uuid::Uuid::new_v4());
      insert_cpu_fixture(&name, &name, cpus, 0, pool).await;
      let mut query = capacity_query(&name, 1);
      query.cpu_cores_required = cores;
      query.cpu_utilization_cap = cap;
      let expected = if eligible { vec![name.clone()] } else { vec![] };
      for balanced in [false, true] {
        assert_eq!(
          selected_names(&query, pool, balanced).await,
          expected,
          "balanced={balanced}, cpu percentages={cpus:?}, cores={cores:?}, cap={cap:?}"
        );
      }
      inserted.push(name);
    }
    delete_fixtures(inserted, pool).await;
    system.state.wait_event_loop().await;
  }

  #[ntex::test]
  async fn capacity_selection_ranks_cpu_and_memory_in_the_same_units() {
    let system = crate::utils::tests::gen_default_test_system().await;
    let pool = &system.state.inner.pool;
    let group = format!("capacity-{}", uuid::Uuid::new_v4());
    let a = format!("{group}-a");
    let b = format!("{group}-b");
    insert_cpu_fixture(&a, &group, &[20.0; 8], 80, pool).await;
    insert_cpu_fixture(&b, &group, &[40.0; 8], 10, pool).await;
    let mut query = capacity_query(&group, 2);
    let cpu_order = [a.as_str(), b.as_str()];
    let memory_order = [b.as_str(), a.as_str()];
    assert_eq!(selected_names(&query, pool, false).await, cpu_order);
    for (cpu_weight, mem_weight, expected) in
      [(0.5, 0.5, memory_order), (0.9, 0.1, cpu_order)]
    {
      query.weights = Some(BalanceWeights {
        cpu_weight,
        mem_weight,
      });
      assert_eq!(selected_names(&query, pool, true).await, expected);
    }
    delete_fixtures(vec![a, b], pool).await;
    system.state.wait_event_loop().await;
  }

  #[ntex::test]
  async fn capacity_selection_hydrates_only_ranked_eligible_nodes_beyond_one_page()
   {
    let system = crate::utils::tests::gen_default_test_system().await;
    let pool = &system.state.inner.pool;
    let group = format!("capacity-{}", uuid::Uuid::new_v4());
    let now = chrono::Utc::now();
    let mut expected = Vec::new();
    let mut inserted = Vec::new();
    // The lowest-load node is also oldest; an ineligible node is newest.
    for index in 0..104 {
      let name = format!("{group}-{index}");
      let mut record =
        node(&name, now - chrono::Duration::seconds(104 - index));
      record.metadata = Some(serde_json::json!({
        "capacity_test": if index < 103 { group.clone() } else { format!("{group}-ineligible") },
      }));
      NodeDb::create_from(record, pool).await.unwrap();
      MetricDb::create_from(
        MetricDb {
          key: uuid::Uuid::new_v4(),
          created_at: now,
          expires_at: now + chrono::Duration::hours(1),
          node_name: name.clone(),
          kind: "nanocl.io/metrs".to_owned(),
          note: None,
          data: serde_json::json!({
            "Cpus": [{"Usage": index as f64 / 2.0}],
            "Memory": {"Total": 1000000, "Used": 1000},
            "Disks": [{"AvailableSpace": 1000000}],
          }),
        },
        pool,
      )
      .await
      .unwrap();
      inserted.push(name.clone());
      if index < 103 {
        expected.push(name);
      }
    }
    let mut query = capacity_query(&group, 103);
    for balanced in [false, true] {
      assert_eq!(selected_names(&query, pool, balanced).await, expected);
    }
    // A sole eligible old node must not disappear behind the newest 100 rows.
    query.cpu_utilization_cap = Some(0.001);
    for balanced in [false, true] {
      assert_eq!(
        selected_names(&query, pool, balanced).await,
        [expected[0].as_str()]
      );
    }
    query.require_constraints_eq[0].1 = format!("{group}-absent");
    for balanced in [false, true] {
      assert!(selected_names(&query, pool, balanced).await.is_empty());
    }
    delete_fixtures(inserted, pool).await;
    system.state.wait_event_loop().await;
  }
}
