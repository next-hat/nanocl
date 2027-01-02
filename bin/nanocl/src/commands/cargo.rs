use std::collections::HashMap;

use futures::{SinkExt, StreamExt, channel::mpsc, stream::FuturesUnordered};
use ntex::rt;

use nanocl_error::io::{FromIo, IoError, IoResult};
use nanocld_client::stubs::{
  cargo::{CargoDeleteQuery, CargoInspect, CargoSummary},
  generic::{GenericFilter, GenericListQueryNsp},
  process::{ProcessLogQuery, ProcessStatsQuery},
  system::{EventActorKind, NativeEventAction},
};

use crate::{
  config::CliConfig,
  models::{
    CargoArg, CargoCommand, CargoCompactRow, CargoCreateOpts, CargoLogsOpts,
    CargoPatchOpts, CargoRestartOpts, CargoRevertOpts, CargoRow, CargoRunOpts,
    CargoStatsOpts, GenericHistoryOpts, GenericRemoveForceOpts,
    GenericRemoveOpts, ProcessStatsRow, SpecHistoryRow,
  },
  utils::{self, cargo::build_cargo_patch},
};

use super::{
  GenericCommand, GenericCommandInspect, GenericCommandLs, GenericCommandRm,
  GenericCommandStart, GenericCommandStop,
  history::{print_revision_history, validate_options},
};

impl GenericCommand for CargoArg {
  fn object_name() -> &'static str {
    "cargoes"
  }
}

impl GenericCommandLs for CargoArg {
  type Item = CargoRow;
  type CompactItem = CargoCompactRow;
  type Args = CargoArg;
  type ApiItem = CargoSummary;

  fn get_key(item: &Self::Item) -> String {
    item.key.clone()
  }

  fn transform_filter(
    _args: &Self::Args,
    filter: &GenericFilter,
    namespace: Option<&str>,
  ) -> impl serde::Serialize {
    GenericListQueryNsp::try_from(filter.clone())
      .unwrap()
      .with_namespace(namespace)
  }
}

impl GenericCommandRm<GenericRemoveForceOpts, CargoDeleteQuery> for CargoArg {
  fn get_query(
    opts: &GenericRemoveOpts<GenericRemoveForceOpts>,
  ) -> Option<CargoDeleteQuery>
  where
    CargoDeleteQuery: serde::Serialize,
  {
    Some(CargoDeleteQuery {
      force: Some(opts.others.force),
    })
  }
}

impl GenericCommandStart for CargoArg {}

impl GenericCommandStop for CargoArg {}

impl GenericCommandInspect for CargoArg {
  type ApiItem = CargoInspect;
}

/// Execute the `nanocl cargo create` command to create a new cargo
async fn exec_cargo_create(
  cli_conf: &CliConfig,
  _args: &CargoArg,
  opts: &CargoCreateOpts,
) -> IoResult<()> {
  let client = &cli_conf.client;
  let cargo = opts.clone().into();
  let item = client
    .create_cargo(&cargo, opts.namespace.as_deref())
    .await?;
  println!("{}", item.spec.cargo_key);
  Ok(())
}

/// Execute the `nanocl cargo restart` command to restart a cargo
async fn exec_cargo_restart(
  cli_conf: &CliConfig,
  _args: &CargoArg,
  opts: &CargoRestartOpts,
) -> IoResult<()> {
  let client = &cli_conf.client;
  for key in &opts.keys {
    utils::process::wait_process_operation(
      key,
      EventActorKind::Cargo,
      NativeEventAction::Restart,
      client,
      client.restart_process_operation("cargo", key),
    )
    .await?;
  }
  Ok(())
}

/// Execute the `nanocl cargo patch` command to patch a cargo
async fn exec_cargo_patch(
  cli_conf: &CliConfig,
  _args: &CargoArg,
  opts: &CargoPatchOpts,
) -> IoResult<()> {
  let client = &cli_conf.client;
  let cargo = client.inspect_cargo(&opts.key).await?;
  let patch = build_cargo_patch(opts, &cargo.spec.containers)?;
  utils::process::wait_process_operation(
    &opts.key,
    EventActorKind::Cargo,
    NativeEventAction::Update,
    client,
    client.patch_cargo_operation(&opts.key, &patch),
  )
  .await?;
  Ok(())
}

/// Execute the `nanocl cargo history` command to list the history of a cargo
async fn exec_cargo_history(
  cli_conf: &CliConfig,
  _args: &CargoArg,
  opts: &GenericHistoryOpts,
) -> IoResult<()> {
  let client = &cli_conf.client;
  validate_options(opts)?;
  let mut histories = client.list_history_cargo(&opts.key).await?;
  histories.sort_by_key(|revision| {
    std::cmp::Reverse((revision.created_at, revision.key))
  });
  print_revision_history(
    opts,
    &cli_conf.user_config.display_format,
    histories,
    |revision| revision.key,
    SpecHistoryRow::from,
  )
}

/// Execute the `nanocl cargo logs` command to list the logs of a cargo
async fn exec_cargo_logs(
  cli_conf: &CliConfig,
  _args: &CargoArg,
  opts: &CargoLogsOpts,
) -> IoResult<()> {
  let client = &cli_conf.client;
  let query = ProcessLogQuery {
    tail: opts.tail.clone(),
    since: opts.since,
    until: opts.until,
    follow: Some(opts.follow),
    timestamps: Some(opts.timestamps),
    stderr: Some(true),
    stdout: Some(true),
  };
  let stream = client
    .logs_processes("cargo", &opts.key, Some(&query))
    .await?;
  utils::print::logs_process_stream(stream).await?;
  Ok(())
}

/// Execute the `nanocl cargo stats` command to list the stats of a cargo
async fn exec_cargo_stats(
  cli_conf: &CliConfig,
  _args: &CargoArg,
  opts: &CargoStatsOpts,
) -> IoResult<()> {
  let client = cli_conf.client.clone();
  let query = ProcessStatsQuery {
    stream: if opts.no_stream { Some(false) } else { None },
    one_shot: Some(false),
  };
  let mut stats_cargoes = HashMap::new();
  let (tx, mut rx) = mpsc::unbounded();
  let futures = opts
    .keys
    .iter()
    .map(|name| {
      let name = name.clone();
      let query = query.clone();
      let mut tx = tx.clone();
      let client = client.clone();
      async move {
        let Ok(mut stream) =
          client.stats_processes("cargo", &name, Some(&query)).await
        else {
          return;
        };
        while let Some(stats) = stream.next().await {
          let stats = match stats {
            Ok(stats) => stats,
            Err(e) => {
              eprintln!("Error: {e}");
              break;
            }
          };
          if let Err(err) = tx.send(stats).await {
            eprintln!("Error: {err}");
            break;
          }
        }
      }
    })
    .collect::<FuturesUnordered<_>>()
    .collect::<Vec<_>>();
  rt::spawn(futures);
  while let Some(stats) = rx.next().await {
    stats_cargoes.insert(stats.name.clone(), stats.clone());
    // convert stats_cargoes in a Arrays of CargoStatsRow
    let stats = stats_cargoes
      .values()
      .map(|stats| ProcessStatsRow::from(stats.clone()))
      .collect::<Vec<ProcessStatsRow>>();
    // clear terminal
    let term = dialoguer::console::Term::stdout();
    let _ = term.clear_screen();
    utils::print::print_table(stats);
  }
  Ok(())
}

/// Execute the `nanocl cargo revert` command to revert a cargo to a previous state
async fn exec_cargo_revert(
  cli_conf: &CliConfig,
  _args: &CargoArg,
  opts: &CargoRevertOpts,
) -> IoResult<()> {
  let client = &cli_conf.client;
  let mut cargo = None;
  utils::process::wait_process_operation(
    &opts.key,
    EventActorKind::Cargo,
    NativeEventAction::Update,
    client,
    async {
      let (response, operation) = client
        .revert_cargo_operation(&opts.key, &opts.history_id)
        .await?;
      cargo = Some(response);
      Ok(operation)
    },
  )
  .await?;
  let cargo = cargo.ok_or_else(|| {
    IoError::invalid_data("Cargo revert", "Accepted response is unavailable")
  })?;
  utils::print::display_format(&cli_conf.user_config.display_format, cargo)
    .map_err(|error| {
      error.map_err_context(|| {
        format!(
          "Cargo revert succeeded; displaying its response as {} failed. Inspect the cargo with --display json or --display yaml instead of repeating the revert",
          cli_conf.user_config.display_format,
        )
      })
    })?;
  Ok(())
}

/// Execute the `nanocl cargo run` command to run a cargo
async fn exec_cargo_run(
  cli_conf: &CliConfig,
  _args: &CargoArg,
  opts: &CargoRunOpts,
) -> IoResult<()> {
  let client = &cli_conf.client;
  let cargo = client
    .create_cargo(&opts.clone().into(), opts.namespace.as_deref())
    .await?;
  utils::process::wait_process_operation(
    &cargo.spec.cargo_key,
    EventActorKind::Cargo,
    NativeEventAction::Start,
    client,
    client.start_process_operation("cargo", &cargo.spec.cargo_key),
  )
  .await?;
  Ok(())
}

/// Function that execute when running `nanocl cargo`
pub async fn exec_cargo(cli_conf: &CliConfig, args: &CargoArg) -> IoResult<()> {
  match &args.command {
    CargoCommand::Resize { options, container } => {
      let current = cli_conf.client.inspect_cargo(&options.key).await?;
      let index = container
        .as_ref()
        .map(|name| {
          current
            .spec
            .containers
            .iter()
            .chain(&current.spec.init_containers)
            .position(|c| &c.name == name)
            .ok_or_else(|| {
              IoError::invalid_input(
                "Cargo resize",
                "Unknown application or init container",
              )
            })
        })
        .transpose()?;
      let request = options.request(
        current.spec.key,
        None,
        current.spec.containers.len() + current.spec.init_containers.len(),
        index.or_else(|| (current.spec.containers.len() == 1).then_some(0)),
      )?;
      let result = cli_conf.client.resize_cargo(&options.key, &request).await?;
      utils::print::display_format(&cli_conf.user_config.display_format, result)
    }
    CargoCommand::List(opts) => {
      CargoArg::exec_ls(
        &cli_conf.client,
        args,
        &opts.list,
        opts.namespace.as_deref(),
      )
      .await
    }
    CargoCommand::Create(opts) => exec_cargo_create(cli_conf, args, opts).await,
    CargoCommand::Remove(opts) => {
      CargoArg::exec_rm(&cli_conf.client, opts).await
    }
    CargoCommand::Start(opts) => {
      CargoArg::exec_start(&cli_conf.client, opts).await
    }
    CargoCommand::Stop(opts) => {
      CargoArg::exec_stop(&cli_conf.client, opts).await
    }
    CargoCommand::Patch(opts) => exec_cargo_patch(cli_conf, args, opts).await,
    CargoCommand::Inspect(opts) => CargoArg::exec_inspect(cli_conf, opts).await,
    CargoCommand::History(opts) => {
      exec_cargo_history(cli_conf, args, opts).await
    }
    CargoCommand::Revert(opts) => exec_cargo_revert(cli_conf, args, opts).await,
    CargoCommand::Logs(opts) => exec_cargo_logs(cli_conf, args, opts).await,
    CargoCommand::Run(opts) => exec_cargo_run(cli_conf, args, opts).await,
    CargoCommand::Restart(opts) => {
      exec_cargo_restart(cli_conf, args, opts).await
    }
    CargoCommand::Stats(opts) => exec_cargo_stats(cli_conf, args, opts).await,
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::models::GenericListOpts;

  #[test]
  fn cargo_list_renders_compact_wide_and_quiet_output() {
    let row = || CargoRow {
      key: "system.same".to_owned(),
      status: "running/running (healthy)".to_owned(),
      instances: "1/1".to_owned(),
      created_at: "2026-09-01T12:00:00Z".parse().unwrap(),
      updated_at: "2026-09-02T12:00:00Z".parse().unwrap(),
      age: "2d".to_owned(),
    };
    let mut opts: GenericListOpts = GenericListOpts::default();
    let compact = CargoArg::render_list(&opts, vec![row()]);
    assert!(compact.contains("AGE"));
    assert!(compact.contains("2d"));
    assert!(compact.contains("system.same"));
    assert!(compact.contains("running/running (healthy)"));
    assert!(!compact.contains("CREATED AT"));
    assert!(!compact.contains("UPDATED AT"));
    assert!(!compact.contains("2026-09"));
    let empty = CargoArg::render_list(&opts, Vec::new());
    assert!(empty.contains("AGE"));
    assert!(!empty.contains("CREATED AT"));

    opts.wide = true;
    let wide = CargoArg::render_list(&opts, vec![row()]);
    assert!(wide.contains("CREATED AT"));
    assert!(wide.contains("UPDATED AT"));
    assert!(
      wide.contains(
        &row()
          .created_at
          .with_timezone(&chrono::Local)
          .format("%Y-%m-%d %H:%M:%S")
          .to_string()
      )
    );
    assert!(
      wide.contains(
        &row()
          .updated_at
          .with_timezone(&chrono::Local)
          .format("%Y-%m-%d %H:%M:%S")
          .to_string()
      )
    );
    assert!(!wide.contains("AGE"));
    let empty = CargoArg::render_list(&opts, Vec::new());
    assert!(empty.contains("CREATED AT"));
    assert!(empty.contains("UPDATED AT"));

    opts.quiet = true;
    assert_eq!(CargoArg::render_list(&opts, vec![row()]), "system.same");
    assert!(CargoArg::render_list(&opts, Vec::new()).is_empty());
    opts.wide = false;
    assert_eq!(
      CargoArg::render_list(&opts, vec![row(), row()]),
      "system.same\nsystem.same"
    );
  }

  #[test]
  fn quiet_output_uses_canonical_key() {
    let row = CargoRow {
      key: "system.same".to_owned(),
      status: String::new(),
      instances: String::new(),
      created_at: chrono::DateTime::UNIX_EPOCH,
      updated_at: chrono::DateTime::UNIX_EPOCH,
      age: String::new(),
    };
    assert_eq!(<CargoArg as GenericCommandLs>::get_key(&row), "system.same");
  }
}
