use std::{
  collections::{BTreeMap, BTreeSet},
  fs::{self, File, OpenOptions},
  future::Future,
  io::{Read, Seek, SeekFrom, Write},
  os::{
    fd::AsRawFd,
    unix::{
      fs::{FileTypeExt, MetadataExt, OpenOptionsExt},
      process::CommandExt,
    },
  },
  process::Stdio,
  sync::Arc,
  time::Duration,
};

use ntex::rt;
use ntex::web;
use tokio::{
  io::{AsyncReadExt, AsyncWriteExt},
  net::UnixStream,
  process::Command,
  time::timeout,
};

use nanocl_error::io::{IoError, IoResult};

use nanocld_client::stubs::proxy::{
  LocationTarget, ProxyHttpLocation, ProxyRule, ProxySsl, ProxySslConfig,
  ProxyStreamProtocol, ResourceProxyRule, StreamTarget,
};

use crate::models::{
  CONF_TEMPLATE, HTTP_TEMPLATE, LocationTemplate, NginxRuleKind,
  STREAM_TEMPLATE, Store, StoreConfigSnapshot, SystemStateRef,
};

use super::rule::{PreparedFile, PreparedSsl, PreparedUpstream};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_secs(1);
const READY_TIMEOUT: Duration = Duration::from_secs(10);
const HEALTH_MARKER: &str = "return 200 \"ncproxy-health $pid ";
const GLOBAL_CONTROLLER_LOCK: &str = "ncproxy-controller.lock";
const GLOBAL_START_FENCE: &str = "ncproxy-nginx.fence";
const GLOBAL_PENDING: &str = "ncproxy-nginx.pending";
const STATE_CONTROLLER_LOCK: &str = ".ncproxy-controller.lock";
const STATE_START_FENCE: &str = ".ncproxy-nginx.fence";
const STATE_PENDING: &str = ".ncproxy-nginx.pending";
const GLOBAL_CONFIG_PENDING: &str = "ncproxy-config.pending";
const STATE_CONFIG_PENDING: &str = ".ncproxy-config.pending";
const FENCE_READY: &[u8] = b"ncproxy-fence-v1 ready\n";
const UPSTREAM_DEPENDENCIES: &str = "# ncproxy-upstreams: ";
// Earlier generators could silently render an HTTP location for a TLS target.
const UPSTREAM_TLS_INTENT: &str = "# ncproxy-upstream-tls: 1\n";

fn requires_upstream_tls(rule: &ResourceProxyRule) -> bool {
  rule.rules.iter().any(|entry| {
    matches!(entry, ProxyRule::Http(http)
    if http.locations.iter().any(|location| matches!(
      &location.target, LocationTarget::Upstream(target) if target.ssl.is_some()
    )))
  })
}

fn unverified_upstream_tls(
  rule: &ResourceProxyRule,
  site: Option<&str>,
) -> bool {
  site.is_some_and(|site| !site.starts_with(UPSTREAM_TLS_INTENT))
    && requires_upstream_tls(rule)
}

fn apply_location_options(
  template: &mut LocationTemplate,
  location: &ProxyHttpLocation,
) {
  template.enable_logging = matches!(&location.target,
    LocationTarget::Upstream(target) if target.enable_logging == Some(true));
  template.client_max_body_size =
    location.client_max_body_size.as_ref().map(|value| {
      serde_json::to_string(value)
        .unwrap()
        .trim_matches('"')
        .to_owned()
    });
  template.client_body_timeout =
    location.client_body_timeout.as_ref().map(|value| {
      serde_json::to_string(value)
        .unwrap()
        .trim_matches('"')
        .to_owned()
    });
  template.request_buffering = location.request_buffering.map(|value| {
    if value {
      "on".to_owned()
    } else {
      "off".to_owned()
    }
  });
  template.response_buffering = location.response_buffering.map(|value| {
    if value {
      "on".to_owned()
    } else {
      "off".to_owned()
    }
  });
  template.cache = location
    .cache
    .as_ref()
    .map(|value| value.as_str().to_owned());
  template.read_timeout = location.read_timeout.as_ref().map(|value| {
    serde_json::to_string(value)
      .unwrap()
      .trim_matches('"')
      .to_owned()
  });
  template.send_timeout = location.send_timeout.as_ref().map(|value| {
    serde_json::to_string(value)
      .unwrap()
      .trim_matches('"')
      .to_owned()
  });
  template.connect_timeout = location.connect_timeout.as_ref().map(|value| {
    serde_json::to_string(value)
      .unwrap()
      .trim_matches('"')
      .to_owned()
  });
  template.next_upstream =
    location.next_upstream.as_ref().map(|_| "off".to_owned());
  template.intercept_errors = location.intercept_errors.map(|value| {
    if value {
      "on".to_owned()
    } else {
      "off".to_owned()
    }
  });
}

#[cfg(test)]
pub async fn ensure_conf(state: &SystemStateRef) -> IoResult<()> {
  let _guard = state.config_lock.lock().await;
  let _fences = admit_fences(&state.store)?;
  ensure_conf_locked(state).await?
}

async fn ensure_conf_locked(state: &SystemStateRef) -> IoResult<IoResult<()>> {
  let state_ref = Arc::clone(state);
  let conf_path = format!("{}/nginx.conf", state_ref.store.dir);
  let default_conf = CONF_TEMPLATE.compile(&liquid::object!({
    "nginx_dir": state_ref.nginx_dir,
    "state_dir": state_ref.store.dir,
    "health_generation": new_health_generation()?,
  }))?;
  begin_config_operation(&state.store)?;
  web::block(move || {
    [
      "sites-available",
      "sites-enabled",
      "streams-available",
      "streams-enabled",
      "log",
      "secrets",
    ]
    .iter()
    .map(|name| {
      fs::create_dir_all(format!("{}/{}", state_ref.store.dir, name))?;
      Ok::<_, IoError>(())
    })
    .collect::<IoResult<Vec<()>>>()?;
    Ok::<_, IoError>(())
  })
  .await?;
  log::trace!(
    "NginxManager: writing default conf to {conf_path}:\n{default_conf}"
  );
  std::fs::write(conf_path, default_conf)?;
  finish_config_validation(
    &state.store,
    None,
    exec_nginx_output(&["-t"], &state.store),
  )
  .await
}

fn gen_conf_path(state_dir: &str) -> String {
  format!("{state_dir}/nginx.conf")
}

// These files must never be removed or replaced while ncproxy or nginx runs.
// The directories must be controlled by the operator; advisory locks cannot
// fence older ncproxy/nginx instances or other programs that ignore them.
fn open_lock(path: &str) -> IoResult<File> {
  let file = OpenOptions::new()
    .read(true)
    .write(true)
    .create(true)
    .mode(0o600)
    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
    .open(path)?;
  let metadata = file.metadata()?;
  if !metadata.is_file()
    || metadata.nlink() != 1
    || metadata.mode() & 0o077 != 0
  {
    return Err(IoError::other("nginx fence", "unsafe lock file"));
  }
  Ok(file)
}

fn lock_exclusive(file: &File) -> IoResult<bool> {
  match file.try_lock() {
    Ok(()) => Ok(true),
    Err(std::fs::TryLockError::WouldBlock) => Ok(false),
    Err(std::fs::TryLockError::Error(err)) => Err(err.into()),
  }
}

pub fn controller_locks(state_dir: &str) -> IoResult<Arc<(File, File)>> {
  controller_locks_in(state_dir, "/run")
}

fn controller_locks_in(
  state_dir: &str,
  run_dir: &str,
) -> IoResult<Arc<(File, File)>> {
  fs::create_dir_all(state_dir)?;
  let dir = fs::metadata(state_dir)?;
  if !dir.is_dir() || dir.mode() & 0o022 != 0 {
    return Err(IoError::other(
      "nginx fence",
      "state directory must not be writable by group or other users",
    ));
  }
  let global = open_lock(&format!("{run_dir}/{GLOBAL_CONTROLLER_LOCK}"))?;
  let local = open_lock(&format!("{state_dir}/{STATE_CONTROLLER_LOCK}"))?;
  if !lock_exclusive(&global)? || !lock_exclusive(&local)? {
    return Err(IoError::other(
      "nginx fence",
      "another ncproxy controller holds the lock",
    ));
  }
  Ok(Arc::new((global, local)))
}

fn read_fence(file: &mut File) -> IoResult<Vec<u8>> {
  file.seek(SeekFrom::Start(0))?;
  let mut value = Vec::new();
  file.take(128).read_to_end(&mut value)?;
  Ok(value)
}

fn write_fence(file: &mut File, value: &[u8], parent: &str) -> IoResult<()> {
  file.set_len(0)?;
  file.seek(SeekFrom::Start(0))?;
  file.write_all(value)?;
  file.sync_all()?;
  File::open(parent)?.sync_all()?;
  Ok(())
}

fn require_no_pending(store: &Store) -> IoResult<()> {
  require_no_pending_in(&store.dir, &store.run_dir)
}

fn require_no_pending_in(state_dir: &str, run_dir: &str) -> IoResult<()> {
  require_no_process_pending_in(state_dir, run_dir)?;
  require_absent(&[
    format!("{run_dir}/{GLOBAL_CONFIG_PENDING}"),
    format!("{state_dir}/{STATE_CONFIG_PENDING}"),
  ])
}

fn require_no_process_pending_in(
  state_dir: &str,
  run_dir: &str,
) -> IoResult<()> {
  require_absent(&[
    format!("{run_dir}/{GLOBAL_PENDING}"),
    format!("{state_dir}/{STATE_PENDING}"),
  ])
}

fn require_absent(paths: &[String]) -> IoResult<()> {
  for path in paths {
    match fs::symlink_metadata(path) {
      Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
      Err(err) => return Err(err.into()),
      Ok(_) => {
        return Err(IoError::other(
          "nginx fence",
          "incomplete nginx operation requires operator intervention",
        ));
      }
    }
  }
  Ok(())
}

fn create_pending(path: &str, parent: &str) -> IoResult<()> {
  let file = OpenOptions::new()
    .write(true)
    .create_new(true)
    .mode(0o600)
    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
    .open(path)?;
  file.sync_all()?;
  File::open(parent)?.sync_all()?;
  Ok(())
}

fn ensure_recovery_pending(path: &str, parent: &str) -> IoResult<()> {
  match fs::symlink_metadata(path) {
    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
      create_pending(path, parent)
    }
    Err(err) => Err(err.into()),
    Ok(metadata)
      if metadata.is_file()
        && metadata.nlink() == 1
        && metadata.mode() & 0o077 == 0 =>
    {
      let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
      let opened = file.metadata()?;
      if opened.dev() != metadata.dev() || opened.ino() != metadata.ino() {
        return Err(IoError::other(
          "nginx fence",
          "pending marker changed during recovery",
        ));
      }
      file.sync_all()?;
      File::open(parent)?.sync_all()?;
      Ok(())
    }
    Ok(_) => Err(IoError::other("nginx fence", "unsafe pending marker")),
  }
}

/// Operator-authorized recovery requires all legacy processes to be stopped.
/// The acknowledgement cannot be established from PID files or locks alone.
pub fn recover_fences(state_dir: &str) -> IoResult<()> {
  let _controllers = controller_locks(state_dir)?;
  if nginx_master(&Store::new(state_dir))?.is_some() {
    return Err(IoError::other(
      "nginx fence",
      "nginx master is still running",
    ));
  }
  recover_fences_in(state_dir, "/run")
}

fn recover_fences_in(state_dir: &str, run_dir: &str) -> IoResult<()> {
  let mut global = open_lock(&format!("{run_dir}/ncproxy-nginx.fence"))?;
  let mut local = open_lock(&format!("{state_dir}/{STATE_START_FENCE}"))?;
  if !lock_exclusive(&global)? || !lock_exclusive(&local)? {
    return Err(IoError::other(
      "nginx fence",
      "nginx still holds a startup lock",
    ));
  }
  ensure_recovery_pending(&format!("{run_dir}/{GLOBAL_PENDING}"), run_dir)?;
  ensure_recovery_pending(&format!("{state_dir}/{STATE_PENDING}"), state_dir)?;
  write_fence(&mut local, FENCE_READY, state_dir)?;
  write_fence(&mut global, FENCE_READY, run_dir)?;
  // Recovery is explicitly authorized only after all nginx processes stop.
  for (dir, name) in [
    (run_dir, GLOBAL_CONFIG_PENDING),
    (state_dir, STATE_CONFIG_PENDING),
  ] {
    ensure_recovery_pending(&format!("{dir}/{name}"), dir)?;
  }
  let store = Store {
    dir: state_dir.to_owned(),
    run_dir: run_dir.to_owned(),
  };
  // Restored configuration must reach disk before recovery removes the
  // durable evidence that a previous transaction was interrupted.
  sync_config_in(&store, &[], true)?;
  finish_config_operation(&store)?;
  finish_nginx_operation_in(state_dir, run_dir)
}

fn begin_nginx_operation(store: &Store) -> IoResult<()> {
  begin_nginx_operation_in(&store.dir, &store.run_dir)
}

fn begin_nginx_operation_in(state_dir: &str, run_dir: &str) -> IoResult<()> {
  require_no_process_pending_in(state_dir, run_dir)?;
  // Create and sync the global marker first, so a crash during the local
  // marker creation cannot admit a controller using another state directory.
  create_pending(&format!("{run_dir}/{GLOBAL_PENDING}"), run_dir)?;
  create_pending(&format!("{state_dir}/{STATE_PENDING}"), state_dir)
}

fn finish_nginx_operation(store: &Store) -> IoResult<()> {
  finish_nginx_operation_in(&store.dir, &store.run_dir)
}

fn finish_nginx_operation_in(state_dir: &str, run_dir: &str) -> IoResult<()> {
  fs::remove_file(format!("{state_dir}/{STATE_PENDING}"))?;
  File::open(state_dir)?.sync_all()?;
  fs::remove_file(format!("{run_dir}/{GLOBAL_PENDING}"))?;
  File::open(run_dir)?.sync_all()?;
  Ok(())
}

// Configuration and subprocess markers have separate lifetimes: nginx -t
// must never clear the transaction protecting earlier file mutations.
fn begin_config_operation(store: &Store) -> IoResult<()> {
  require_no_pending(store)?;
  create_pending(
    &format!("{}/{GLOBAL_CONFIG_PENDING}", store.run_dir),
    &store.run_dir,
  )?;
  create_pending(&format!("{}/{STATE_CONFIG_PENDING}", store.dir), &store.dir)
}

fn finish_config_operation(store: &Store) -> IoResult<()> {
  fs::remove_file(format!("{}/{STATE_CONFIG_PENDING}", store.dir))?;
  File::open(&store.dir)?.sync_all()?;
  fs::remove_file(format!("{}/{GLOBAL_CONFIG_PENDING}", store.run_dir))?;
  File::open(&store.run_dir)?.sync_all()?;
  Ok(())
}

fn sync_config(store: &Store, credentials: &[&str]) -> IoResult<()> {
  sync_config_in(store, credentials, false)
}

fn sync_config_in(
  store: &Store,
  credentials: &[&str],
  allow_missing_dirs: bool,
) -> IoResult<()> {
  for name in [
    "sites-available",
    "sites-enabled",
    "streams-available",
    "streams-enabled",
    "secrets",
  ] {
    let path = format!("{}/{name}", store.dir);
    let entries = match fs::read_dir(&path) {
      Ok(entries) => entries,
      Err(err)
        if err.kind() == std::io::ErrorKind::NotFound
          && (allow_missing_dirs || name == "secrets") =>
      {
        continue;
      }
      Err(err) => return Err(err.into()),
    };
    for entry in entries {
      let entry = entry?;
      if entry.file_type()?.is_file() {
        File::open(entry.path())?.sync_all()?;
      }
    }
    File::open(path)?.sync_all()?;
  }
  for path in credentials
    .iter()
    .map(|p| p.to_string())
    .chain([gen_conf_path(&store.dir)])
  {
    match File::open(&path) {
      Ok(file) => file.sync_all()?,
      Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
      Err(err) => return Err(err.into()),
    }
    // A rejected candidate can reference a parent that never existed.
    if let Some(parent) = std::path::Path::new(&path).parent() {
      match File::open(parent) {
        Ok(dir) => dir.sync_all()?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
        Err(err) => return Err(err.into()),
      }
    }
  }
  File::open(&store.dir)?.sync_all()?;
  Ok(())
}

fn prepare_state_fence(file: &mut File, state_dir: &str) -> IoResult<()> {
  let marker = read_fence(file)?;
  if marker == FENCE_READY {
    return Ok(());
  }
  if !marker.is_empty() {
    return Err(IoError::other(
      "nginx fence",
      "startup state is incomplete or invalid; operator intervention is required",
    ));
  }
  // Existing configuration can belong to an older child that has not yet
  // published its PID or bound its socket. Operator migration is required.
  for path in [
    gen_conf_path(state_dir),
    format!("{state_dir}/nginx-health.sock"),
  ] {
    match fs::symlink_metadata(path) {
      Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
      Err(err) => return Err(err.into()),
      Ok(_) => {
        return Err(IoError::other(
          "nginx fence",
          "legacy state requires operator migration",
        ));
      }
    }
  }
  write_fence(file, FENCE_READY, state_dir)
}

fn master_holds_fence(master: (u32, u64), file: &File) -> IoResult<bool> {
  let target = file.metadata()?;
  let dir = format!("/proc/{}/fd", master.0);
  for entry in fs::read_dir(dir)? {
    let entry = entry?;
    let fd = entry.file_name();
    let meta = match fs::metadata(entry.path()) {
      Ok(meta) => meta,
      Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
      Err(err) => return Err(err.into()),
    };
    if meta.dev() != target.dev() || meta.ino() != target.ino() {
      continue;
    }
    let info = fs::read_to_string(format!(
      "/proc/{}/fdinfo/{}",
      master.0,
      fd.to_string_lossy()
    ))?;
    if info.lines().any(|line| {
      let words: Vec<_> = line.split_whitespace().collect();
      words.first() == Some(&"lock:")
        && words.get(2) == Some(&"FLOCK")
        && words.get(3) == Some(&"ADVISORY")
        && words.get(4) == Some(&"WRITE")
    }) {
      return Ok(read_process_stat(master.0)?.is_some_and(
        |(_, started, state)| {
          started == master.1 && !matches!(state, 'Z' | 'X' | 'x')
        },
      ));
    }
  }
  Ok(false)
}

// A busy fence is safe to adopt only when the current managed master has
// inherited both locks. Any partial acquisition or missing process is
// ambiguous: in particular, nginx may still be starting after a timeout.
fn admit_fences(store: &Store) -> IoResult<Option<(File, File)>> {
  let state_dir = &store.dir;
  let mut global =
    open_lock(&format!("{}/{GLOBAL_START_FENCE}", store.run_dir))?;
  let mut local = open_lock(&format!("{state_dir}/{STATE_START_FENCE}"))?;
  let global_locked = lock_exclusive(&global)?;
  let local_locked = lock_exclusive(&local)?;
  require_no_pending(store)?;
  let master = nginx_master(store)?;
  if !global_locked || !local_locked {
    if global_locked || local_locked {
      return Err(IoError::other(
        "nginx fence",
        "startup locks have different owners",
      ));
    }
    if read_fence(&mut global)? != FENCE_READY
      || read_fence(&mut local)? != FENCE_READY
    {
      return Err(IoError::other(
        "nginx fence",
        "startup state is incomplete or invalid; operator intervention is required",
      ));
    }
    if let Some(master) = master
      && master_holds_fence(master, &global)?
      && master_holds_fence(master, &local)?
      && nginx_master(store)? == Some(master)
    {
      return Ok(None);
    }
    return Err(IoError::other(
      "nginx fence",
      "startup is in progress or ownership is ambiguous",
    ));
  }
  if master.is_some() {
    return Err(IoError::other(
      "nginx fence",
      "running nginx does not hold startup locks",
    ));
  }
  let global_marker = read_fence(&mut global)?;
  if global_marker != FENCE_READY && !global_marker.is_empty() {
    return Err(IoError::other(
      "nginx fence",
      "global startup state is incomplete or invalid; operator intervention is required",
    ));
  }
  prepare_state_fence(&mut local, state_dir)?;
  if global_marker.is_empty() {
    write_fence(&mut global, FENCE_READY, &store.run_dir)?;
  }
  Ok(Some((global, local)))
}

fn parse_pid(value: &str) -> IoResult<u32> {
  value
    .trim()
    .parse::<u32>()
    .ok()
    .filter(|pid| *pid > 1)
    .ok_or_else(|| IoError::invalid_data("nginx process", "invalid PID"))
}

/// Return parent PID, process start time and state from Linux procfs.
fn parse_process_stat(stat: &str) -> IoResult<(u32, u64, char)> {
  let fields = stat
    .rsplit_once(')')
    .map(|(_, fields)| fields.split_whitespace().collect::<Vec<_>>())
    .ok_or_else(|| IoError::invalid_data("nginx process", "invalid stat"))?;
  let parsed = (|| {
    let state = *fields.first()?;
    if state.len() != 1 {
      return None;
    }
    Some((
      fields.get(1)?.parse().ok()?,
      fields.get(19)?.parse().ok()?,
      state.chars().next()?,
    ))
  })();
  parsed.ok_or_else(|| IoError::invalid_data("nginx process", "invalid stat"))
}

fn read_process_stat(pid: u32) -> IoResult<Option<(u32, u64, char)>> {
  match fs::read_to_string(format!("/proc/{pid}/stat")) {
    Ok(stat) => parse_process_stat(&stat).map(Some),
    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
    Err(err) => Err(err.into()),
  }
}

fn process_title(cmdline: &[u8]) -> &[u8] {
  cmdline.split(|byte| *byte == 0).next().unwrap_or_default()
}

fn is_master_title(title: &[u8], conf_path: &str) -> bool {
  title.starts_with(b"nginx: master process ")
    && title.ends_with(format!(" -c {conf_path}").as_bytes())
}

/// Absence is distinct from unreadable state or an unrelated PID. Only an
/// absent/dead master permits a start; a dubious PID file must fail closed.
fn nginx_master(store: &Store) -> IoResult<Option<(u32, u64)>> {
  let conf_path = gen_conf_path(&store.dir);
  let pid = match fs::read_to_string(nginx_pid_path(store)) {
    Ok(pid) => parse_pid(&pid)?,
    Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
    Err(err) => return Err(err.into()),
  };
  let Some((_, started, state)) = read_process_stat(pid)? else {
    return Ok(None);
  };
  if matches!(state, 'Z' | 'X' | 'x') {
    return Ok(None);
  }
  let title = fs::read(format!("/proc/{pid}/cmdline"))?;
  let executable = fs::read_link(format!("/proc/{pid}/exe"))?;
  if !is_master_title(process_title(&title), &conf_path)
    || !executable
      .file_name()
      .is_some_and(|name| name == "nginx" || name == "nginx (deleted)")
  {
    return Err(IoError::other(
      "nginx process",
      "PID file does not identify the managed nginx master",
    ));
  }
  if matches!(state, 'T' | 't') {
    return Err(IoError::other("nginx process", "master is stopped"));
  }
  Ok(Some((pid, started)))
}

fn child_processes(master: u32) -> IoResult<Vec<(u32, u64)>> {
  let children =
    fs::read_to_string(format!("/proc/{master}/task/{master}/children"))?;
  let mut result = Vec::new();
  for child in children.split_whitespace() {
    let pid = parse_pid(child)?;
    if let Some((parent, started, _)) = read_process_stat(pid)?
      && parent == master
    {
      // Include children whose titles still look like the master: they may
      // be old workers stuck during initialization.
      result.push((pid, started));
    }
  }
  Ok(result)
}

fn serving_worker(parent: u32, state: char, title: &[u8], master: u32) -> bool {
  parent == master
    && matches!(state, 'R' | 'S' | 'D')
    && process_title(title) == b"nginx: worker process"
}

fn new_health_generation() -> IoResult<String> {
  let mut bytes = [0u8; 16];
  openssl::rand::rand_bytes(&mut bytes).map_err(|err| {
    IoError::other("nginx health generation", &err.to_string())
  })?;
  Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn health_generation(conf: &str) -> IoResult<&str> {
  let mut matches = conf.match_indices(HEALTH_MARKER);
  let index = matches
    .next()
    .filter(|_| matches.next().is_none())
    .map(|(index, _)| index + HEALTH_MARKER.len())
    .ok_or_else(|| {
      IoError::invalid_data(
        "nginx health",
        "missing or ambiguous health marker",
      )
    })?;
  conf[index..]
    .split_once("\\n\";")
    .map(|(generation, _)| generation)
    .filter(|generation| {
      generation.len() == 32
        && generation.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
    .ok_or_else(|| {
      IoError::invalid_data("nginx health", "invalid health marker")
    })
}

fn replace_health_generation(conf: &str, generation: &str) -> IoResult<String> {
  let previous = health_generation(conf)?;
  Ok(conf.replacen(
    &format!("{HEALTH_MARKER}{previous}\\n\";"),
    &format!("{HEALTH_MARKER}{generation}\\n\";"),
    1,
  ))
}

fn parse_health_response(response: &[u8], generation: &str) -> IoResult<u32> {
  let response = std::str::from_utf8(response)
    .map_err(|_| IoError::invalid_data("nginx health", "non-UTF8 response"))?;
  let (headers, body) = response.split_once("\r\n\r\n").ok_or_else(|| {
    IoError::invalid_data("nginx health", "incomplete HTTP response")
  })?;
  let status = headers.lines().next().unwrap_or_default();
  let mut fields = body.split_whitespace();
  let marker = fields.next();
  let pid = fields.next();
  let token = fields.next();
  if !matches!(status, "HTTP/1.0 200 OK" | "HTTP/1.1 200 OK")
    || marker != Some("ncproxy-health")
    || token != Some(generation)
    || fields.next().is_some()
    || !body.ends_with('\n')
  {
    return Err(IoError::other(
      "nginx health",
      "unexpected response or configuration generation",
    ));
  }
  parse_pid(pid.unwrap_or_default())
}

async fn probe_worker(
  store: &Store,
  master: (u32, u64),
  generation: &str,
) -> IoResult<(u32, u64)> {
  let pid = timeout(PROBE_TIMEOUT, async {
    let mut socket =
      UnixStream::connect(format!("{}/nginx-health.sock", store.dir)).await?;
    socket
      .write_all(
        b"GET / HTTP/1.0\r\nHost: localhost\r\nConnection: close\r\n\r\n",
      )
      .await?;
    let mut response = Vec::new();
    socket.take(4097).read_to_end(&mut response).await?;
    if response.len() > 4096 {
      return Err(IoError::invalid_data("nginx health", "oversized response"));
    }
    parse_health_response(&response, generation)
  })
  .await
  .map_err(|_| IoError::other("nginx health", "local request timed out"))??;
  let stat = read_process_stat(pid)?;
  let title = fs::read(format!("/proc/{pid}/cmdline"))?;
  if let Some((parent, started, state)) = stat
    && serving_worker(parent, state, &title, master.0)
    && nginx_master(store)? == Some(master)
  {
    return Ok((pid, started));
  }
  Err(IoError::other(
    "nginx health",
    "response was not from a live worker of the current master",
  ))
}

async fn wait_for_worker(
  store: &Store,
  master: (u32, u64),
  generation: &str,
  previous: &[(u32, u64)],
) -> IoResult<()> {
  timeout(READY_TIMEOUT, async {
    loop {
      if nginx_master(store)? != Some(master) {
        return Err(IoError::other(
          "nginx health",
          "master changed while waiting",
        ));
      }
      if let Ok(worker) = probe_worker(store, master, generation).await
        && !previous.contains(&worker)
      {
        return Ok(());
      }
      ntex::time::sleep(Duration::from_millis(100)).await;
    }
  })
  .await
  .map_err(|_| {
    IoError::other(
      "nginx health",
      "new serving worker did not become ready within 10s",
    )
  })?
}

fn nginx_pid_path(store: &Store) -> String {
  format!("{}/nginx.pid", store.run_dir)
}

fn nginx_command(args: &[&str], store: &Store) -> Command {
  // nginx -t opens/creates its PID file without writing a PID. Route that
  // check to /dev/null so validation cannot leave an empty runtime PID file,
  // including when the check is cancelled or fails.
  let pid_path = if args.contains(&"-t") {
    "/dev/null".to_owned()
  } else {
    nginx_pid_path(store)
  };
  let mut command = Command::new("nginx");
  command
    .args(args)
    .arg("-g")
    .arg(format!("pid {pid_path};"))
    .arg("-c")
    .arg(gen_conf_path(&store.dir))
    .stdin(Stdio::null())
    .kill_on_drop(true);
  command
}

async fn exec_nginx_output(
  args: &[&str],
  store: &Store,
) -> IoResult<std::process::Output> {
  Ok(
    timeout(COMMAND_TIMEOUT, nginx_command(args, store).output())
      .await
      .map_err(|_| IoError::other("exec", "nginx command timed out"))??,
  )
}

fn check_nginx_output(output: std::process::Output) -> IoResult<()> {
  if output.status.success() {
    return Ok(());
  }
  let mut message = String::from_utf8_lossy(&output.stdout).into_owned();
  message.push_str(String::from_utf8_lossy(&output.stderr).as_ref());
  Err(IoError::other("exec", &message))
}

/// Do not capture streams inherited by the daemon: EOF may never arrive.
async fn start_nginx_cmd(
  store: &Store,
  fences: &(File, File),
) -> IoResult<std::process::ExitStatus> {
  let mut command = nginx_command(&[], store);
  let fds = [fences.0.as_raw_fd(), fences.1.as_raw_fd()];
  // The parent retains close-on-exec. Only the child clears it, so nginx's
  // master inherits the locked open-file descriptions through fork/exec.
  unsafe {
    command.as_std_mut().pre_exec(move || {
      for fd in fds {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        if flags < 0
          || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0
        {
          return Err(std::io::Error::last_os_error());
        }
      }
      Ok(())
    });
  }
  let status = timeout(
    COMMAND_TIMEOUT,
    command
      .stdout(Stdio::null())
      .stderr(Stdio::inherit())
      .status(),
  )
  .await
  .map_err(|_| IoError::other("exec", "nginx start timed out"))??;
  Ok(status)
}

fn confirm_health_socket_absent(path: &str) -> IoResult<()> {
  match fs::symlink_metadata(path) {
    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
    Err(err) => Err(err.into()),
    Ok(_) => Err(IoError::other(
      "nginx health socket",
      "health socket path appeared during cleanup",
    )),
  }
}

/// Remove only a disconnected health socket, preserving live or unrelated paths.
async fn remove_stale_health_socket(state_dir: &str) -> IoResult<()> {
  let path = format!("{state_dir}/nginx-health.sock");
  let metadata = match fs::symlink_metadata(&path) {
    Ok(metadata) => metadata,
    Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
    Err(err) => return Err(err.into()),
  };
  if !metadata.file_type().is_socket() {
    return Err(IoError::other(
      "nginx health socket",
      "health socket path is not a socket",
    ));
  }
  match timeout(PROBE_TIMEOUT, UnixStream::connect(&path)).await {
    Ok(Ok(_)) => {
      return Err(IoError::other(
        "nginx health socket",
        "health socket is still accepting connections",
      ));
    }
    Ok(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => {
      return confirm_health_socket_absent(&path);
    }
    Ok(Err(err)) if err.kind() == std::io::ErrorKind::ConnectionRefused => (),
    Ok(Err(err)) => return Err(err.into()),
    Err(_) => {
      return Err(IoError::other(
        "nginx health socket",
        "health socket connection timed out",
      ));
    }
  }
  // Do not delete a replacement installed while the liveness probe ran.
  let current = match fs::symlink_metadata(&path) {
    Ok(metadata) => metadata,
    Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
    Err(err) => return Err(err.into()),
  };
  if !current.file_type().is_socket()
    || current.dev() != metadata.dev()
    || current.ino() != metadata.ino()
  {
    return Err(IoError::other(
      "nginx health socket",
      "health socket path changed during cleanup",
    ));
  }
  match fs::remove_file(&path) {
    Ok(()) => Ok(()),
    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
    Err(err) => Err(err.into()),
  }
}

pub async fn ensure_started(store: &Store) -> IoResult<()> {
  let Some(fences) = admit_fences(store)? else {
    return Ok(());
  };
  start_with_fences(store, fences).await
}

pub async fn initialize(state: &SystemStateRef) -> IoResult<()> {
  let _guard = state.config_lock.lock().await;
  let fences = admit_fences(&state.store)?;
  if !initial_configuration_ready(ensure_conf_locked(state).await)? {
    return Ok(());
  }
  if let Some(fences) = fences {
    start_with_fences(&state.store, fences).await?;
  }
  Ok(())
}

fn initial_configuration_ready(
  validation: IoResult<IoResult<()>>,
) -> IoResult<bool> {
  match validation? {
    Ok(()) => Ok(true),
    Err(err) => {
      log::warn!(
        "nginx::initialize: configuration rejected; awaiting rule reconciliation: {err}"
      );
      Ok(false)
    }
  }
}

async fn start_with_fences(
  store: &Store,
  fences: (File, File),
) -> IoResult<()> {
  let state_dir = &store.dir;
  let conf_path = gen_conf_path(state_dir);
  match fs::remove_file(nginx_pid_path(store)) {
    Ok(()) => (),
    Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
    Err(err) => return Err(err.into()),
  }
  remove_stale_health_socket(state_dir).await?;
  log::warn!("nginx: master is absent or dead, starting");
  // A crash or cancellation at any point after this leaves a persistent
  // ambiguous state. Never infer safety from a free lock in that case.
  begin_nginx_operation(store)?;
  let status = start_nginx_cmd(store, &fences).await?;
  if !status.success() {
    settle_failed_start(store, fences)?;
    return Err(IoError::other(
      "nginx start",
      &format!("nginx failed to start with status {status}"),
    ));
  }
  let conf = fs::read_to_string(&conf_path)?;
  let generation = health_generation(&conf)?;
  let mut observed_master = None;
  let ready = timeout(READY_TIMEOUT, async {
    // The daemonizing parent can exit before its child publishes the PID file
    // and updates its process title. Only this post-launch wait retries both.
    let master = loop {
      if let Ok(Some(master)) = nginx_master(store) {
        break master;
      }
      ntex::time::sleep(Duration::from_millis(100)).await;
    };
    observed_master = Some(master);
    if !master_holds_fence(master, &fences.0)?
      || !master_holds_fence(master, &fences.1)?
      || nginx_master(store)? != Some(master)
    {
      return Err(IoError::other(
        "nginx fence",
        "master did not inherit startup locks",
      ));
    }
    wait_for_worker(store, master, generation, &[]).await?;
    if nginx_master(store)? != Some(master)
      || !master_holds_fence(master, &fences.0)?
      || !master_holds_fence(master, &fences.1)?
    {
      return Err(IoError::other(
        "nginx fence",
        "master changed or lost startup locks before readiness",
      ));
    }
    Ok::<_, IoError>(())
  })
  .await
  .map_err(|_| {
    IoError::other(
      "nginx start",
      "master and worker did not become ready within 10s",
    )
  })
  .and_then(|result| result);
  if let Err(err) = ready {
    if let Some(master) = observed_master {
      return finish_verified_operation(
        store,
        Err(err),
        managed_master_holds_fences(store, master),
      );
    }
    return Err(err);
  }
  finish_nginx_operation(store)?;
  Ok(())
}

// Drop, never unlock, our inherited open-file descriptions. A separately
// opened fence can be acquired only when no launcher/child retains its lock.
fn settle_failed_start(store: &Store, fences: (File, File)) -> IoResult<()> {
  drop(fences);
  let global = open_lock(&format!("{}/{GLOBAL_START_FENCE}", store.run_dir))?;
  let local = open_lock(&format!("{}/{STATE_START_FENCE}", store.dir))?;
  if lock_exclusive(&global)?
    && lock_exclusive(&local)?
    && nginx_master(store)?.is_none()
  {
    finish_nginx_operation(store)?;
  }
  Ok(())
}

pub fn spawn(state: &SystemStateRef) {
  let store = state.store.clone();
  let config_lock = Arc::clone(&state.config_lock);
  rt::Arbiter::new().handle().spawn(async move {
    loop {
      {
        let _guard = config_lock.lock().await;
        let health = async {
          ensure_started(&store).await?;
          let conf_path = gen_conf_path(&store.dir);
          let master = nginx_master(&store)?.ok_or_else(|| {
            IoError::other("nginx health", "master disappeared")
          })?;
          let conf = fs::read_to_string(&conf_path)?;
          probe_worker(&store, master, health_generation(&conf)?).await
        }
        .await;
        if let Err(err) = health {
          // Repeated HUPs can accumulate workers stuck during initialization.
          // Keep a live unhealthy master intact and report the failed probe.
          log::warn!("nginx::monitor: {err}");
        }
      }
      ntex::time::sleep(Duration::from_secs(2)).await;
    }
  });
}

pub async fn test(store: &Store) -> IoResult<()> {
  log::info!("nginx::test: starting");
  validation_result(store, exec_nginx_output(&["-t"], store)).await??;
  log::info!("nginx::test: done");
  Ok(())
}

// The outer error means validation did not settle. Only the inner result
// establishes that the validator exited and configuration can be restored.
async fn validation_result<C>(
  store: &Store,
  command: C,
) -> IoResult<IoResult<()>>
where
  C: Future<Output = IoResult<std::process::Output>>,
{
  begin_nginx_operation(store)?;
  let output = command.await?;
  // A normal nonzero exit was reaped, so rollback is safe. Timeouts,
  // cancellation and I/O errors leave the pending markers in place.
  finish_nginx_operation(store)?;
  Ok(check_nginx_output(output))
}

async fn finish_config_validation<C>(
  store: &Store,
  previous: Option<&str>,
  command: C,
) -> IoResult<IoResult<()>>
where
  C: Future<Output = IoResult<std::process::Output>>,
{
  let result = validation_result(store, command).await?;
  // Reload restores the previous generation. Initial configuration keeps
  // the completely written default so rejected rules can be corrected.
  if result.is_err()
    && let Some(previous) = previous
  {
    fs::write(gen_conf_path(&store.dir), previous)?;
  }
  sync_config(store, &[])?;
  finish_config_operation(store)?;
  Ok(result)
}

pub async fn reload(store: &Store) -> IoResult<()> {
  log::info!("nginx::reload: starting");
  ensure_started(store).await?;
  let conf_path = gen_conf_path(&store.dir);
  let master = nginx_master(store)?.ok_or_else(|| {
    IoError::other("nginx reload", "master disappeared before reload")
  })?;
  let previous = child_processes(master.0)?;
  let conf = fs::read_to_string(&conf_path)?;
  let generation = new_health_generation()?;
  let updated = replace_health_generation(&conf, &generation)?;
  begin_config_operation(store)?;
  fs::write(&conf_path, updated)?;
  finish_config_validation(
    store,
    Some(&conf),
    exec_nginx_output(&["-t"], store),
  )
  .await??;
  if nginx_master(store)? != Some(master) {
    return Err(IoError::other(
      "nginx reload",
      "master changed before reload",
    ));
  }
  reload_operation(
    store,
    exec_nginx_output(&["-s", "reload"], store),
    wait_for_worker(store, master, &generation, &previous),
    || managed_master_holds_fences(store, master),
  )
  .await?;
  log::info!("nginx::reload: done");
  Ok(())
}

fn managed_master_holds_fences(
  store: &Store,
  master: (u32, u64),
) -> IoResult<bool> {
  if nginx_master(store)? != Some(master) {
    return Ok(false);
  }
  let global = open_lock(&format!("{}/{GLOBAL_START_FENCE}", store.run_dir))?;
  let local = open_lock(&format!("{}/{STATE_START_FENCE}", store.dir))?;
  Ok(
    master_holds_fence(master, &global)?
      && master_holds_fence(master, &local)?
      && nginx_master(store)? == Some(master),
  )
}

async fn reload_operation<C, R, V>(
  store: &Store,
  command: C,
  readiness: R,
  verify_master: V,
) -> IoResult<()>
where
  C: Future<Output = IoResult<std::process::Output>>,
  R: Future<Output = IoResult<()>>,
  V: FnOnce() -> IoResult<bool>,
{
  begin_nginx_operation(store)?;
  // Only an output establishes that the signaler was reaped. Command errors
  // and cancellation retain the markers because the outcome is unknown.
  let output = command.await?;
  let result = match check_nginx_output(output) {
    Ok(()) => readiness.await,
    Err(err) => Err(err),
  };
  // A known command failure or readiness failure must not permanently block
  // this controller, provided the same managed master still holds its fences.
  finish_verified_operation(store, result, verify_master())
}

fn finish_verified_operation(
  store: &Store,
  result: IoResult<()>,
  verified: IoResult<bool>,
) -> IoResult<()> {
  let settlement = match verified {
    Ok(true) => finish_nginx_operation(store),
    Ok(false) => Err(IoError::other(
      "nginx operation",
      "master changed or lost startup locks before operation completed",
    )),
    Err(err) => Err(err),
  };
  if let Err(settlement) = settlement {
    return Err(match result {
      Err(original) => IoError::other(
        "nginx operation",
        &format!("{original}; could not settle operation: {settlement}"),
      ),
      Ok(()) => settlement,
    });
  }
  result
}

async fn rollback_config(
  snapshot: &StoreConfigSnapshot,
  original_error: IoError,
  store: &Store,
) -> IoResult<()> {
  match store.restore_config(snapshot).await {
    Ok(()) => {
      let paths = snapshot
        .credentials
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>();
      sync_config(store, &paths)?;
      finish_config_operation(store)?;
      Err(original_error)
    }
    Err(rollback_error) => Err(IoError::other(
      "nginx configuration rollback",
      &format!(
        "candidate failed: {original_error}; rollback failed: {rollback_error}"
      ),
    )),
  }
}

async fn config_transaction<F, Fut>(
  store: &Store,
  credential_paths: &[&str],
  operation: F,
) -> IoResult<()>
where
  F: FnOnce() -> Fut,
  Fut: Future<Output = IoResult<()>>,
{
  let snapshot = store.snapshot_config(credential_paths).await?;
  begin_config_operation(store)?;
  match operation().await {
    Ok(()) => {
      sync_config(store, credential_paths)?;
      finish_config_operation(store)
    }
    Err(err) => {
      if require_no_process_pending_in(&store.dir, &store.run_dir).is_err() {
        return Err(IoError::other(
          "nginx configuration",
          &format!(
            "{err}; rollback skipped because nginx operation is incomplete"
          ),
        ));
      }
      rollback_config(&snapshot, err, store).await
    }
  }
}

pub async fn add_rule(
  name: &str,
  rule: &ResourceProxyRule,
  state: &SystemStateRef,
) -> IoResult<()> {
  const MAX_PREPARATIONS: usize = 3;
  let (proposal, previously_accepted, mut epoch) = {
    let accepted = state.accepted_rules.lock().await;
    (
      accepted.begin_proposal(name),
      accepted.get(name).is_some(),
      accepted.dependency_epoch,
    )
  };
  for _ in 0..MAX_PREPARATIONS {
    let mut prepared = prepare_rule(name, rule, state).await?;
    let _guard = state.config_lock.lock().await;
    {
      let accepted = state.accepted_rules.lock().await;
      if !proposal.is_current() {
        return Err(IoError::interrupted(
          "Proxy rule",
          "declaration superseded",
        ));
      }
      if accepted.dependency_epoch != epoch {
        epoch = accepted.dependency_epoch;
        continue;
      }
    }
    if let Some(err) = prepared.resolution_error.take() {
      return Err(err);
    }
    let _fences = admit_fences(&state.store)?;
    if let Some(err) = prepared.invalid_dependency.take() {
      // Allow creating an unavailable rule before its TLS secret exists.
      // Preserve an existing declaration, including files predating bootstrap.
      if previously_accepted || state.store.has_rule(name).await? {
        return Err(err);
      }
    }
    commit_rule(name, &prepared, state).await?;
    state
      .accepted_rules
      .lock()
      .await
      .apply(name.to_owned(), rule.clone());
    return Ok(());
  }
  Err(IoError::interrupted(
    "Proxy rule",
    "dependencies kept changing during preparation",
  ))
}

pub(crate) async fn add_rule_if_current(
  name: &str,
  rule: &ResourceProxyRule,
  generation: u64,
  state: &SystemStateRef,
) -> IoResult<bool> {
  let prepared = prepare_rule(name, rule, state).await;
  let _guard = state.config_lock.lock().await;
  if state.accepted_rules.lock().await.generation != generation {
    return Ok(false);
  }
  let previous = state.store.read_site(name).await?;
  let unverified = unverified_upstream_tls(rule, previous.as_deref());
  let mut prepared = match prepared {
    Ok(prepared) => prepared,
    Err(err) => {
      if unverified {
        let report = |withdrawal| withdrawal_error(&err, withdrawal);
        let _fences = admit_fences(&state.store).map_err(report)?;
        withdraw_invalid_rules([name], state)
          .await
          .map_err(report)?;
      }
      return Err(err);
    }
  };
  if !unverified
    && prepared.can_retain()
    && let Some(err) = prepared.resolution_error.take()
  {
    if previous.is_some() || state.store.has_rule(name).await? {
      return Err(err);
    }
    prepared.resolution_error = Some(err);
  }
  if prepared.site.is_none() && (unverified || !prepared.can_retain()) {
    prepared.site = previous.as_deref().and_then(deny_site);
  }
  let _fences = admit_fences(&state.store)?;
  let result = commit_rule(name, &prepared, state).await;
  if let Err(err) = result {
    if unverified || !prepared.can_retain() {
      withdraw_invalid_rules([name], state)
        .await
        .map_err(|withdrawal| withdrawal_error(&err, withdrawal))?;
    }
    return Err(err);
  }
  state.event_emitter.emit_reload().await;
  // In a mixed failure, publish the revocation first and retry resolution
  // for the other unavailable dependencies.
  match prepared.resolution_error {
    Some(err) => Err(err),
    None => Ok(true),
  }
}

async fn commit_rule(
  name: &str,
  prepared: &PreparedRule,
  state: &SystemStateRef,
) -> IoResult<()> {
  let credential_paths = prepared
    .files
    .iter()
    .map(|file| file.path.as_str())
    .collect::<Vec<_>>();
  config_transaction(&state.store, &credential_paths, || async {
    apply_prepared_rule(name, prepared, state).await?;
    self::test(&state.store).await
  })
  .await
}

/// Reserve the listeners and names from the last validated ncproxy HTTP
/// template, including pre-upgrade files. Removing a named server entirely
/// lets nginx select a less specific virtual host on the same socket.
fn deny_site(previous: &str) -> Option<String> {
  let mut denied = String::new();
  let mut lines = previous.lines();
  while lines.any(|line| line == "server {") {
    let mut tls = false;
    denied.push_str("server {\n");
    for line in lines.by_ref().take_while(|line| *line != "}") {
      if line.starts_with("  listen ") {
        tls |= line.ends_with(" ssl;") || line.ends_with(" quic;");
      } else if !line.starts_with("  server_name ") {
        continue;
      }
      denied.push_str(line);
      denied.push('\n');
    }
    if tls {
      denied.push_str("  ssl_reject_handshake on;\n");
    }
    denied.push_str("  return 503;\n}\n");
  }
  (!denied.is_empty()).then(|| format!("{UPSTREAM_TLS_INTENT}{denied}"))
}

fn withdrawal_error(candidate: &IoError, mut withdrawal: IoError) -> IoError {
  let mut context =
    format!("candidate failed: {candidate}; safety withdrawal failed");
  if let Some(operation) = &withdrawal.context {
    context.push_str(" in ");
    context.push_str(operation);
  }
  withdrawal.context = Some(context);
  withdrawal
}

/// A separate validation failure can roll back a confirmed TLS revocation or
/// workload omission. Withdraw the affected rules in a second checked transaction.
/// The caller still owns the config lock and nginx admission fences.
async fn withdraw_invalid_rules<'a>(
  names: impl IntoIterator<Item = &'a str>,
  state: &SystemStateRef,
) -> IoResult<()> {
  let mut active = Vec::new();
  for name in names {
    if state.store.has_rule(name).await? {
      active.push(name);
    }
  }
  if !active.is_empty() {
    config_transaction(&state.store, &[], || async {
      for name in active {
        let previous = state.store.read_site(name).await?;
        let denied = previous.as_deref().and_then(deny_site);
        state
          .store
          .replace_rule(name, denied.as_deref(), None)
          .await?;
      }
      self::test(&state.store).await
    })
    .await?;
    state.event_emitter.emit_reload().await;
  }
  Ok(())
}

#[derive(Default)]
pub(crate) struct PreparedRule {
  site: Option<String>,
  stream: Option<String>,
  upstreams: Vec<(PreparedUpstream, NginxRuleKind)>,
  files: Vec<PreparedFile>,
  /// Stopped and missing workloads are valid omissions in a declaration.
  omitted_workload: bool,
  /// A definitive dependency failure forbids retaining the previous forwarding.
  invalid_dependency: Option<IoError>,
  /// Recovery retries operational failures, while expected omissions remain
  /// driven by the normal Cargo/VM/Secret events.
  resolution_error: Option<IoError>,
}

impl PreparedRule {
  fn can_retain(&self) -> bool {
    self.invalid_dependency.is_none() && !self.omitted_workload
  }
}

fn annotate_rule_dependencies(prepared: &mut PreparedRule) -> IoResult<()> {
  let mut sites = BTreeSet::new();
  let mut streams = BTreeSet::new();
  for (upstream, kind) in &prepared.upstreams {
    match kind {
      NginxRuleKind::Site => sites.insert(&upstream.key),
      NginxRuleKind::Stream => streams.insert(&upstream.key),
    };
  }
  for (config, dependencies) in
    [(&mut prepared.site, sites), (&mut prepared.stream, streams)]
  {
    if let Some(config) = config {
      // These dependencies were actually prepared, unlike omitted declaration
      // targets or literal URL hosts. The header shares the config transaction.
      *config = format!(
        "{UPSTREAM_DEPENDENCIES}{}\n{config}",
        serde_json::to_string(&dependencies)?
      );
    }
  }
  Ok(())
}

fn retryable_resolution_error(error: &IoError) -> bool {
  use std::io::ErrorKind;

  if let Some(http) = error
    .inner
    .get_ref()
    .and_then(|cause| cause.downcast_ref::<nanocl_error::http::HttpError>())
  {
    // HttpError conversion uses InvalidData even for server failures.
    http.status.is_server_error()
      || http.status == ntex::http::StatusCode::REQUEST_TIMEOUT
      || http.status == ntex::http::StatusCode::TOO_MANY_REQUESTS
  } else {
    match (error.inner.kind(), error.context.as_deref()) {
      (ErrorKind::InvalidInput | ErrorKind::NotFound, _) => false,
      (
        ErrorKind::InvalidData,
        Some(
          "Cargo"
          | "Process"
          | "TargetKey"
          | "UpstreamTarget"
          | "Network gateway"
          | "Network listener"
          | "Unable to deserialize ProxySslConfig",
        ),
      ) => false,
      // InvalidData also represents malformed daemon responses. Only the
      // explicit semantic contexts produced by the resolvers above are
      // expected omissions; unknown failures must remain retryable.
      _ => true,
    }
  }
}

fn record_resolution_error(
  error: IoError,
  failure: &mut Option<IoError>,
) -> bool {
  if !retryable_resolution_error(&error) {
    return false;
  }
  failure.get_or_insert(error);
  true
}

fn record_dependency_error(
  error: IoError,
  retry: &mut Option<IoError>,
  invalid: &mut Option<IoError>,
) {
  if retryable_resolution_error(&error) {
    retry.get_or_insert(error);
  } else {
    invalid.get_or_insert(error);
  }
}

async fn prepare_rule(
  name: &str,
  rule: &ResourceProxyRule,
  state: &SystemStateRef,
) -> IoResult<PreparedRule> {
  // Validate before resolving upstreams or preparing any credential files.
  if rule.rules.iter().any(|rule| {
    matches!(rule, ProxyRule::Stream(stream)
      if matches!(stream.protocol, ProxyStreamProtocol::Udp) && stream.ssl.is_some())
  }) {
    return Err(IoError::invalid_input(
      "Proxy stream",
      "TLS is not supported for UDP stream rules",
    ));
  }
  // Resolve every referenced secret once, even when a listener or workload
  // lookup would stop rendering before reaching its location.
  let mut secrets = BTreeMap::new();
  let mut resolution_error = None;
  let mut invalid_dependency = None;
  let mut omitted_workload = false;
  for secret in super::resource::tls_secrets(rule).collect::<BTreeSet<_>>() {
    let deleted = state
      .accepted_rules
      .lock()
      .await
      .pending_secret_deletions
      .contains(secret);
    let result = if deleted {
      Err(IoError::not_found("TLS secret", secret))
    } else {
      super::rule::prepare_tls_secret(secret, state).await
    };
    match result {
      Ok(ssl) => {
        secrets.insert(secret, ssl);
      }
      Err(err) => {
        log::warn!("Unable to resolve TLS secret {secret} for {name}: {err}");
        record_dependency_error(
          err,
          &mut resolution_error,
          &mut invalid_dependency,
        );
      }
    }
  }

  let mut prepared = match render_rule(
    name,
    rule,
    state,
    &mut secrets,
    &mut resolution_error,
    &mut omitted_workload,
  )
  .await
  {
    Ok(rendered) => rendered,
    // A listener failure may leave no safely renderable candidate. Preserve
    // both outcomes: withdraw on a definitive failure and retry a transient.
    Err(err)
      if invalid_dependency.is_some()
        || resolution_error.is_some()
        || (omitted_workload && retryable_resolution_error(&err)) =>
    {
      record_dependency_error(
        err,
        &mut resolution_error,
        &mut invalid_dependency,
      );
      PreparedRule::default()
    }
    Err(err) => return Err(err),
  };
  prepared.omitted_workload = omitted_workload;
  prepared.invalid_dependency = invalid_dependency;
  prepared.resolution_error = resolution_error;
  if requires_upstream_tls(rule)
    && let Some(site) = &mut prepared.site
  {
    site.insert_str(0, UPSTREAM_TLS_INTENT);
  }
  Ok(prepared)
}

fn resolved_ssl(
  ssl: &ProxySsl,
  secrets: &mut BTreeMap<&str, PreparedSsl>,
  files: &mut Vec<PreparedFile>,
) -> Option<ProxySslConfig> {
  match ssl {
    ProxySsl::Config(config) => Some(config.clone()),
    ProxySsl::Secret(name) => {
      let secret = secrets.get_mut(name.as_str())?;
      files.append(&mut secret.files);
      Some(secret.config.clone())
    }
  }
}

async fn render_rule(
  name: &str,
  rule: &ResourceProxyRule,
  state: &SystemStateRef,
  secrets: &mut BTreeMap<&str, PreparedSsl>,
  resolution_error: &mut Option<IoError>,
  omitted_workload: &mut bool,
) -> IoResult<PreparedRule> {
  let mut stream_conf = String::new();
  let mut http_conf = String::new();
  let mut upstreams = Vec::new();
  let mut files = Vec::new();
  for rule in &rule.rules {
    match rule {
      ProxyRule::Stream(stream_rule) => {
        let listen = super::rule::get_network_addr(
          &stream_rule.network,
          stream_rule.port,
          &state.client,
        )
        .await?;
        let upstream =
          match super::rule::gen_stream_upstream(&stream_rule.target, state)
            .await
          {
            Err(err) => {
              log::warn!("{err} {:#?}", stream_rule.target);
              if !record_resolution_error(err, resolution_error) {
                *omitted_workload = true;
              }
              continue;
            }
            Ok(upstream) => upstream,
          };
        let ssl = stream_rule
          .ssl
          .as_ref()
          .and_then(|ssl| resolved_ssl(ssl, secrets, &mut files));
        if stream_rule.ssl.is_some() && ssl.is_none() {
          continue;
        }
        let data = STREAM_TEMPLATE.compile(&liquid::object!({
          "state_dir": state.store.dir,
          "enable_logging": matches!(&stream_rule.target,
            StreamTarget::Upstream(target) if target.enable_logging == Some(true)),
          "listen": listen,
          "udp": matches!(stream_rule.protocol, ProxyStreamProtocol::Udp),
          "key": name,
          "upstream_key": upstream.key,
          "ssl": ssl,
        }))?;
        upstreams.push((upstream, NginxRuleKind::Stream));
        stream_conf += &data;
      }
      ProxyRule::Http(http_rule) => {
        let mut locations = vec![];
        let listen = super::rule::get_network_addr(
          &http_rule.network,
          http_rule.port.unwrap_or(80),
          &state.client,
        )
        .await?;
        let listen_https = super::rule::get_network_addr(
          &http_rule.network,
          http_rule.port.unwrap_or(443),
          &state.client,
        )
        .await?;
        let ssl = http_rule
          .ssl
          .as_ref()
          .and_then(|ssl| resolved_ssl(ssl, secrets, &mut files));
        let hsts_config =
          super::rule::gen_hsts_config(http_rule.hsts.clone()).await;
        let hide_upstream = http_rule.ssl.is_some() && ssl.is_none();
        for location in &http_rule.locations {
          match &location.target {
            LocationTarget::Upstream(upstream) => {
              // Keep failed locations from falling through to a broader route
              // when another dependency change requires a partial commit.
              let unavailable = || LocationTemplate {
                path: location.path.clone(),
                unavailable: true,
                ..Default::default()
              };
              let prepared_upstream =
                match super::rule::gen_upstream(upstream, state).await {
                  Err(err) => {
                    log::warn!(
                      "Unable to resolve upstream {} for {name}: {err}",
                      upstream.key
                    );
                    let retry = record_resolution_error(err, resolution_error);
                    if !retry {
                      *omitted_workload = true;
                    }
                    if !hide_upstream && (retry || upstream.ssl.is_some()) {
                      locations.push(unavailable());
                    }
                    continue;
                  }
                  // A failed frontend TLS lookup may be transient. Check the
                  // workload before deciding whether its old route can stay.
                  Ok(_) if hide_upstream => continue,
                  Ok(upstream) => upstream,
                };
              let (scheme, ssl) = match &upstream.ssl {
                Some(ssl) => match resolved_ssl(ssl, secrets, &mut files) {
                  Some(config) => ("https", Some(config)),
                  None => {
                    locations.push(unavailable());
                    continue;
                  }
                },
                None => ("http", None),
              };
              let mut rendered = LocationTemplate {
                unavailable: false,
                path: location.path.clone(),
                enable_logging: false,
                limit_req: location.limit_req.clone(),
                upstream_key: format!("{scheme}://{}", prepared_upstream.key),
                redirect: None,
                upstream_path: upstream.path.clone().unwrap_or("/".to_owned()),
                version: location.version,
                allowed_ips: location.allowed_ips.clone(),
                headers: location.headers.clone(),
                ssl,
                client_max_body_size: None,
                client_body_timeout: None,
                request_buffering: None,
                response_buffering: None,
                cache: None,
                read_timeout: None,
                send_timeout: None,
                connect_timeout: None,
                next_upstream: None,
                intercept_errors: None,
              };
              apply_location_options(&mut rendered, location);
              upstreams.push((prepared_upstream, NginxRuleKind::Site));
              locations.push(rendered);
            }
            _ if hide_upstream => continue,
            LocationTarget::Unix(unix) => {
              let prepared_upstream =
                super::rule::gen_unix_target(unix).await?;
              let mut rendered = LocationTemplate {
                unavailable: false,
                path: location.path.clone(),
                enable_logging: false,
                upstream_key: format!("http://{}", prepared_upstream.key),
                redirect: None,
                limit_req: location.limit_req.clone(),
                upstream_path: "/".to_owned(),
                version: location.version,
                allowed_ips: location.allowed_ips.clone(),
                headers: location.headers.clone(),
                ssl: None,
                client_max_body_size: None,
                client_body_timeout: None,
                request_buffering: None,
                response_buffering: None,
                cache: None,
                read_timeout: None,
                send_timeout: None,
                connect_timeout: None,
                next_upstream: None,
                intercept_errors: None,
              };
              apply_location_options(&mut rendered, location);
              upstreams.push((prepared_upstream, NginxRuleKind::Site));
              locations.push(rendered);
            }
            LocationTarget::Http(http) => {
              let mut rendered = LocationTemplate {
                unavailable: false,
                path: location.path.clone(),
                enable_logging: false,
                upstream_key: http.url.clone(),
                limit_req: location.limit_req.clone(),
                version: location.version,
                upstream_path: "/".to_owned(),
                allowed_ips: location.allowed_ips.clone(),
                headers: location.headers.clone(),
                redirect: http.redirect.clone().map(|r| format!("{r}")),
                ssl: None,
                client_max_body_size: None,
                client_body_timeout: None,
                request_buffering: None,
                response_buffering: None,
                cache: None,
                read_timeout: None,
                send_timeout: None,
                connect_timeout: None,
                next_upstream: None,
                intercept_errors: None,
              };
              apply_location_options(&mut rendered, location);
              locations.push(rendered);
            }
          }
        }
        let data = HTTP_TEMPLATE.compile(&liquid::object!({
          "state_dir": state.store.dir,
          "key": name,
          "limit_req_zone": http_rule.limit_req_zone,
          "listen": listen,
          "listen_https": listen_https,
          "domain": http_rule.domain,
          "locations": locations,
          "ssl": ssl,
          "hsts": hsts_config,
          "http3": http_rule.http3,
          "hide_upstream": hide_upstream,
        }))?;
        http_conf += &data;
      }
    }
  }
  let mut prepared = PreparedRule {
    site: (!http_conf.is_empty()).then_some(http_conf),
    stream: (!stream_conf.is_empty()).then_some(stream_conf),
    upstreams,
    files,
    ..Default::default()
  };
  annotate_rule_dependencies(&mut prepared)?;
  Ok(prepared)
}

async fn apply_prepared_rule(
  name: &str,
  prepared: &PreparedRule,
  state: &SystemStateRef,
) -> IoResult<()> {
  for file in &prepared.files {
    tokio::fs::write(&file.path, &file.data).await?;
  }
  for (upstream, kind) in &prepared.upstreams {
    state
      .store
      .write_conf_file(&upstream.key, &upstream.content, kind)
      .await?;
  }
  state
    .store
    .replace_rule(name, prepared.site.as_deref(), prepared.stream.as_deref())
    .await
}

async fn prepare_rebuild<'a>(
  rules: &'a [(String, ResourceProxyRule)],
  state: &SystemStateRef,
) -> IoResult<(Vec<(&'a str, PreparedRule)>, Option<IoError>)> {
  let mut prepared_rules = Vec::with_capacity(rules.len());
  let mut resolution_error = None;
  for (name, rule) in rules {
    let prepared = match prepare_rule(name, rule, state).await {
      Ok(prepared) => prepared,
      Err(err) => {
        log::warn!("nginx::recovery: unable to prepare rule {name}: {err}");
        let mut prepared = PreparedRule::default();
        if retryable_resolution_error(&err) {
          prepared.resolution_error = Some(err);
        } else if requires_upstream_tls(rule) {
          prepared.invalid_dependency = Some(err);
        } else {
          continue;
        }
        prepared
      }
    };
    if let Some(err) = &prepared.resolution_error {
      resolution_error.get_or_insert_with(|| err.clone());
    }
    prepared_rules.push((name.as_str(), prepared));
  }
  Ok((prepared_rules, resolution_error))
}

fn retain_rule_files(
  name: &str,
  previous: &BTreeMap<String, String>,
  candidate: &mut BTreeMap<String, String>,
) {
  let Some(config) = previous.get(&format!("{name}.conf")) else {
    return;
  };
  candidate.insert(format!("{name}.conf"), config.clone());
  // Never infer ownership from proxy_pass hosts: literal URLs can collide
  // with generated upstream names, even ones omitted from this rule.
  let Some(metadata) = config
    .strip_prefix(UPSTREAM_TLS_INTENT)
    .unwrap_or(config)
    .lines()
    .next()
    .and_then(|line| line.strip_prefix(UPSTREAM_DEPENDENCIES))
  else {
    return;
  };
  let Ok(dependencies) = serde_json::from_str::<Vec<String>>(metadata) else {
    return;
  };
  for key in dependencies {
    if let Some(upstream) = previous.get(&format!("{key}.conf")) {
      let mut declaration = upstream.split_whitespace();
      if declaration.next() == Some("upstream")
        && declaration.next() == Some(key.as_str())
      {
        candidate.insert(format!("{key}.conf"), upstream.clone());
      }
    }
  }
}

fn materialize_rebuild(
  prepared: &[(&str, PreparedRule)],
  previous: &StoreConfigSnapshot,
  unverified: &BTreeSet<&str>,
) -> StoreConfigSnapshot {
  let mut candidate = StoreConfigSnapshot {
    credentials: previous.credentials.clone(),
    ..Default::default()
  };
  // Retain validated output through a transient. On first publication the
  // prepared candidate can serve healthy paths and reserve unavailable ones.
  let retain = |name: &str, rule: &PreparedRule| {
    if rule.resolution_error.is_none()
      || !rule.can_retain()
      || unverified.contains(name)
    {
      return false;
    }
    let path = format!("{name}.conf");
    previous.sites.contains_key(&path) || previous.streams.contains_key(&path)
  };
  for (name, rule) in prepared {
    if retain(name, rule) {
      retain_rule_files(name, &previous.sites, &mut candidate.sites);
      retain_rule_files(name, &previous.streams, &mut candidate.streams);
    }
  }
  for (name, rule) in prepared {
    if retain(name, rule) {
      continue;
    }
    if let Some(site) = &rule.site {
      candidate.sites.insert(format!("{name}.conf"), site.clone());
    } else if (unverified.contains(name) || !rule.can_retain())
      && let Some(site) = previous
        .sites
        .get(&format!("{name}.conf"))
        .and_then(|site| deny_site(site))
    {
      candidate.sites.insert(format!("{name}.conf"), site);
    }
    if let Some(stream) = &rule.stream {
      candidate
        .streams
        .insert(format!("{name}.conf"), stream.clone());
    }
    for (upstream, kind) in &rule.upstreams {
      let files = match kind {
        NginxRuleKind::Site => &mut candidate.sites,
        NginxRuleKind::Stream => &mut candidate.streams,
      };
      files.insert(format!("{}.conf", upstream.key), upstream.content.clone());
    }
    for file in &rule.files {
      candidate
        .credentials
        .insert(file.path.clone(), Some(file.data.as_bytes().to_vec()));
    }
  }
  candidate
}

/// Identify the accepted rule's changes that a rejected bulk transaction
/// would roll back, including rotations that leave the nginx text unchanged.
fn rule_changed_in_rebuild(
  name: &str,
  rule: &PreparedRule,
  previous: &StoreConfigSnapshot,
  candidate: &StoreConfigSnapshot,
) -> bool {
  let path = format!("{name}.conf");
  previous.sites.get(&path) != candidate.sites.get(&path)
    || previous.streams.get(&path) != candidate.streams.get(&path)
    || rule.upstreams.iter().any(|(upstream, kind)| {
      let path = format!("{}.conf", upstream.key);
      match kind {
        NginxRuleKind::Site => {
          previous.sites.get(&path) != candidate.sites.get(&path)
        }
        NginxRuleKind::Stream => {
          previous.streams.get(&path) != candidate.streams.get(&path)
        }
      }
    })
    || rule.files.iter().any(|file| {
      previous.credentials.get(&file.path)
        != candidate.credentials.get(&file.path)
    })
}

async fn finish_rebuild<C>(
  changed: bool,
  commit: C,
  emitter: &crate::models::EventEmitter,
  resolution_error: Option<IoError>,
) -> IoResult<()>
where
  C: Future<Output = IoResult<()>>,
{
  if changed {
    commit.await?;
    emitter.emit_reload().await;
  }
  match resolution_error {
    Some(err) => Err(err),
    None => Ok(()),
  }
}

/// Replace every managed rule from the controller's accepted declarations.
///
/// Materialization prunes deleted declarations while retaining prior files for
/// still-declared rules with transient resolution failures. Expected omissions,
/// such as stopped Cargoes, follow normal callback behavior. Identical candidates
/// need no transaction or reload; operational failures still request a retry.
/// A rejected candidate rolls back. An independent checked transaction then
/// withdraws superseded forwarding for invalid TLS or confirmed workload omissions.
pub(crate) async fn rebuild_rules(
  rules: &[(String, ResourceProxyRule)],
  generation: u64,
  state: &SystemStateRef,
  retry: &mut BTreeSet<String>,
) -> IoResult<()> {
  let (prepared_rules, resolution_error) =
    prepare_rebuild(rules, state).await?;
  let _guard = state.config_lock.lock().await;
  if state.accepted_rules.lock().await.generation != generation {
    return Err(IoError::interrupted(
      "Proxy recovery",
      "declarations or dependencies changed while resolving rules",
    ));
  }
  let _fences = admit_fences(&state.store)?;
  let credential_paths = prepared_rules
    .iter()
    .flat_map(|(_, prepared)| {
      prepared.files.iter().map(|file| file.path.as_str())
    })
    .collect::<Vec<_>>();
  let previous = state.store.snapshot_config(&credential_paths).await?;
  let unverified = rules
    .iter()
    .filter_map(|(name, rule)| {
      let site = previous
        .sites
        .get(&format!("{name}.conf"))
        .map(String::as_str);
      unverified_upstream_tls(rule, site).then_some(name.as_str())
    })
    .collect::<BTreeSet<_>>();
  let candidate = materialize_rebuild(&prepared_rules, &previous, &unverified);
  let changed = candidate != previous
    || !state.store.config_links_match(&candidate).await?;
  finish_rebuild(
    changed,
    async {
      let mut validation_failed = false;
      let result =
        config_transaction(&state.store, &credential_paths, || async {
          state.store.restore_config(&candidate).await?;
          let result = self::test(&state.store).await;
          validation_failed = result.is_err();
          result
        })
        .await;
      if let Err(err) = &result {
        let mut invalid = Vec::new();
        for (name, rule) in &prepared_rules {
          if unverified.contains(name)
            || rule_changed_in_rebuild(name, rule, &previous, &candidate)
          {
            if validation_failed {
              retry.insert((*name).to_owned());
            }
            if unverified.contains(name) || !rule.can_retain() {
              invalid.push(*name);
            }
          }
        }
        withdraw_invalid_rules(invalid, state)
          .await
          .map_err(|withdrawal| withdrawal_error(err, withdrawal))?;
      }
      result
    },
    &state.event_emitter,
    resolution_error,
  )
  .await
}

pub async fn del_rule(name: &str, state: &SystemStateRef) -> IoResult<()> {
  let _guard = state.config_lock.lock().await;
  let _fences = admit_fences(&state.store)?;
  config_transaction(&state.store, &[], || async {
    state.store.replace_rule(name, None, None).await
  })
  .await?;
  state.accepted_rules.lock().await.remove(name);
  Ok(())
}

#[cfg(test)]
mod tests {
  use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
  };

  use super::*;

  const GENERATION: &str = "0123456789abcdef0123456789abcdef";
  const NEXT_GENERATION: &str = "abcdef0123456789abcdef0123456789";

  #[test]
  fn failed_safety_withdrawal_reports_both_errors() {
    let candidate = IoError::invalid_data("nginx -t", "candidate rejected");
    let source = std::io::Error::from_raw_os_error(libc::EACCES);
    let withdrawal = IoError::with_context("config fence", source);
    let reported = withdrawal_error(&candidate, withdrawal);
    assert_eq!(reported.inner.raw_os_error(), Some(libc::EACCES));
    let message = reported.to_string();
    assert!(message.contains("nginx -t: Candidate rejected"));
    assert!(
      message.contains(
        "safety withdrawal failed in config fence: Permission denied"
      )
    );
  }

  fn test_state(dir: &str) -> SystemStateRef {
    let (sender, _) = futures::channel::mpsc::unbounded();
    Arc::new(crate::models::SystemState {
      store: Store::isolated(dir),
      client: nanocld_client::NanocldClient::connect_with_unix_default(),
      event_emitter: crate::models::EventEmitter(Arc::new(sender)),
      nginx_dir: String::new(),
      config_lock: Arc::new(futures::lock::Mutex::new(())),
      accepted_rules: Default::default(),
      _controller_locks: None,
    })
  }

  #[ntex::test]
  async fn recovery_commits_available_routes_without_retrying_expected_omissions()
   {
    use futures::StreamExt;

    let state = test_state("unused");
    let unavailable = serde_json::from_value(serde_json::json!({
      "Rules": [{
        "Network": "Local",
        "Protocol": "Tcp",
        "Port": 9000,
        "Target": { "Uri": "127.0.0.1:9001" }
      }]
    }))
    .unwrap();
    let available = serde_json::from_value(serde_json::json!({
      "Rules": [{
        "Network": "Local",
        "Protocol": "Tcp",
        "Port": 9001,
        "Target": { "UnixPath": "/unused/upstream.sock" }
      }]
    }))
    .unwrap();
    // Both preparation paths avoid daemon calls and filesystem access.
    let declarations = vec![
      ("unavailable".to_owned(), unavailable),
      ("available".to_owned(), available),
    ];
    let (prepared, failure) =
      prepare_rebuild(&declarations, &state).await.unwrap();
    assert!(prepared[0].1.stream.is_none());
    assert!(prepared[1].1.stream.as_ref().unwrap().contains("9001"));
    assert!(failure.is_none());

    let committed = std::cell::Cell::new(false);
    let (sender, mut reloads) = futures::channel::mpsc::unbounded();
    let emitter = crate::models::EventEmitter(Arc::new(sender));
    finish_rebuild(
      true,
      async {
        committed.set(true);
        Ok(())
      },
      &emitter,
      failure,
    )
    .await
    .unwrap();
    assert!(committed.get());
    assert!(matches!(
      reloads.next().await,
      Some(crate::models::SystemEventKind::Reload)
    ));
  }

  #[test]
  fn resolution_retry_preserves_server_and_response_failures() {
    use nanocl_error::http::HttpError;

    let mut failure = None;
    for error in [
      IoError::invalid_data("Cargo", "no serving replica"),
      IoError::invalid_data("Process", "no running address"),
      IoError::invalid_input("StreamTarget", "uri not supported"),
      IoError::not_found("Secret", "deleted"),
      IoError::invalid_data("Network gateway", "missing gateway"),
      IoError::invalid_data("Network listener", "invalid listener"),
      HttpError::not_found("deleted target").into(),
    ] {
      record_resolution_error(error, &mut failure);
      assert!(failure.is_none());
    }
    for error in [
      IoError::invalid_data("HTTP 404", "unrecognized response"),
      IoError::invalid_data("Unable to inspect cargo", "malformed response"),
      IoError::invalid_data("Network", "daemon info has no node name"),
      std::io::Error::from(std::io::ErrorKind::TimedOut).into(),
      HttpError::new(ntex::http::StatusCode::BAD_GATEWAY, "unavailable").into(),
    ] {
      record_resolution_error(error, &mut failure);
      assert!(failure.take().is_some());
    }
  }

  #[ntex::test]
  async fn recovery_retries_server_failure_after_committing_available_routes() {
    use futures::StreamExt;
    use nanocl_error::http::HttpError;

    let mut failure = None;
    record_resolution_error(
      HttpError::new(
        ntex::http::StatusCode::SERVICE_UNAVAILABLE,
        "temporarily unavailable",
      )
      .into(),
      &mut failure,
    );
    assert!(failure.is_some());
    let committed = std::cell::Cell::new(false);
    let (sender, mut reloads) = futures::channel::mpsc::unbounded();
    let emitter = crate::models::EventEmitter(Arc::new(sender));
    let error = finish_rebuild(
      true,
      async {
        committed.set(true);
        Ok(())
      },
      &emitter,
      failure,
    )
    .await
    .unwrap_err();
    assert!(committed.get());
    assert!(matches!(
      reloads.next().await,
      Some(crate::models::SystemEventKind::Reload)
    ));
    assert!(error.to_string().contains("temporarily unavailable"));
  }

  #[ntex::test]
  async fn recovery_commit_failure_does_not_request_reload() {
    use futures::StreamExt;

    let (sender, mut reloads) = futures::channel::mpsc::unbounded();
    let emitter = crate::models::EventEmitter(Arc::new(sender));
    let error = finish_rebuild(
      true,
      async { Err(IoError::other("Config", "validation rejected")) },
      &emitter,
      Some(IoError::other("Upstream", "temporarily unavailable")),
    )
    .await
    .unwrap_err();
    assert_eq!(error.context.as_deref(), Some("Config"));
    assert_eq!(error.inner.to_string(), "validation rejected");
    drop(emitter);
    assert!(reloads.next().await.is_none());
  }

  #[ntex::test]
  async fn recovery_isolates_rule_preparation_failures() {
    use futures::StreamExt;

    let state = test_state("unused");
    let rejected = serde_json::from_value(serde_json::json!({
      "Rules": [{
        "Network": "Local",
        "Protocol": "Udp",
        "Port": 9000,
        "Ssl": {
          "Certificate": "/unused/server.crt",
          "CertificateKey": "/unused/server.key"
        },
        "Target": { "UnixPath": "/unused/rejected.sock" }
      }]
    }))
    .unwrap();
    let available = serde_json::from_value(serde_json::json!({
      "Rules": [{
        "Network": "Local",
        "Protocol": "Tcp",
        "Port": 9001,
        "Target": { "UnixPath": "/unused/available.sock" }
      }]
    }))
    .unwrap();
    let declarations = vec![
      ("rejected".to_owned(), rejected),
      ("available".to_owned(), available),
    ];
    // UDP/TLS validation and Unix-target rendering perform no I/O.
    let (prepared, failure) =
      prepare_rebuild(&declarations, &state).await.unwrap();
    assert_eq!(prepared.len(), 1);
    assert_eq!(prepared[0].0, "available");
    assert!(prepared[0].1.stream.as_ref().unwrap().contains("9001"));
    assert!(
      prepared[0].1.stream.as_ref().unwrap().starts_with(
        "# ncproxy-upstreams: [\"unix--unused-available.sock\"]\n"
      )
    );
    assert!(failure.is_none());
    let committed = std::cell::Cell::new(false);
    let (sender, mut reloads) = futures::channel::mpsc::unbounded();
    let emitter = crate::models::EventEmitter(Arc::new(sender));
    finish_rebuild(
      true,
      async {
        committed.set(true);
        Ok(())
      },
      &emitter,
      failure,
    )
    .await
    .unwrap();
    assert!(committed.get());
    assert!(matches!(
      reloads.next().await,
      Some(crate::models::SystemEventKind::Reload)
    ));
  }

  #[test]
  fn tls_reconciliation_rebuild_retains_transients_and_prunes_omissions() {
    let previous = StoreConfigSnapshot {
      sites: BTreeMap::from([
        (
          "live.conf".into(),
          "# ncproxy-upstreams: [\"global.live-80-cargo\"]\nproxy_pass http://global.live-80-cargo/path;".into(),
        ),
        (
          "global.live-80-cargo.conf".into(),
          "upstream global.live-80-cargo { server old; }".into(),
        ),
        (
          "deleted.conf".into(),
          "proxy_pass http://deleted-upstream/;".into(),
        ),
        (
          "deleted-upstream.conf".into(),
          "upstream deleted-upstream { server old; }".into(),
        ),
      ]),
      ..Default::default()
    };
    // Cover both a direct failure (no candidate) and a transient error captured
    // inside preparation after part of the rule was rendered.
    for partial in [None, Some("incomplete replacement".to_owned())] {
      let mut prepared = vec![(
        "live",
        PreparedRule {
          site: partial,
          stream: None,
          upstreams: Vec::new(),
          files: Vec::new(),
          omitted_workload: false,
          invalid_dependency: None,
          resolution_error: Some(IoError::other(
            "Lookup",
            "temporarily unavailable",
          )),
        },
      )];
      let candidate =
        materialize_rebuild(&prepared, &previous, &BTreeSet::new());
      assert_eq!(
        candidate.sites.get("live.conf"),
        previous.sites.get("live.conf")
      );
      assert_eq!(
        candidate.sites.get("global.live-80-cargo.conf"),
        previous.sites.get("global.live-80-cargo.conf")
      );
      assert!(!candidate.sites.contains_key("deleted.conf"));
      assert!(!candidate.sites.contains_key("deleted-upstream.conf"));

      let first = materialize_rebuild(
        &prepared,
        &StoreConfigSnapshot::default(),
        &BTreeSet::new(),
      );
      assert_eq!(first.sites.get("live.conf"), prepared[0].1.site.as_ref());

      // Once a target is known to have no serving endpoints, rebuilding
      // must remove it even if another lookup in the same rule needs retry.
      prepared[0].1.omitted_workload = true;
      let candidate =
        materialize_rebuild(&prepared, &previous, &BTreeSet::new());
      assert_eq!(
        candidate.sites.get("live.conf"),
        prepared[0].1.site.as_ref()
      );
      assert!(!candidate.sites.contains_key("global.live-80-cargo.conf"));
    }
  }

  #[test]
  fn materialization_updates_shared_upstreams_and_credential_bytes() {
    let previous = StoreConfigSnapshot {
      streams: BTreeMap::from([
        (
          "retained.conf".into(),
          "# ncproxy-upstreams: [\"private.apps.shared-5432-vm\"]\nproxy_pass private.apps.shared-5432-vm;".into(),
        ),
        (
          "private.apps.shared-5432-vm.conf".into(),
          "upstream private.apps.shared-5432-vm { server old; }".into(),
        ),
      ]),
      credentials: BTreeMap::from([(
        "certificate".into(),
        Some(b"old".to_vec()),
      )]),
      ..Default::default()
    };
    let prepared = vec![
      (
        "retained",
        PreparedRule {
          site: None,
          stream: None,
          upstreams: Vec::new(),
          files: Vec::new(),
          omitted_workload: false,
          invalid_dependency: None,
          resolution_error: Some(IoError::other("Lookup", "unavailable")),
        },
      ),
      (
        "available",
        PreparedRule {
          site: None,
          stream: Some("proxy_pass private.apps.shared-5432-vm;".into()),
          upstreams: vec![(
            PreparedUpstream {
              key: "private.apps.shared-5432-vm".into(),
              content:
                "upstream private.apps.shared-5432-vm { server current; }"
                  .into(),
            },
            NginxRuleKind::Stream,
          )],
          files: vec![PreparedFile {
            path: "certificate".into(),
            data: "new".into(),
          }],
          omitted_workload: false,
          invalid_dependency: None,
          resolution_error: None,
        },
      ),
    ];
    let candidate = materialize_rebuild(&prepared, &previous, &BTreeSet::new());
    assert_eq!(
      candidate.streams.get("retained.conf"),
      previous.streams.get("retained.conf")
    );
    assert_eq!(
      candidate
        .streams
        .get("private.apps.shared-5432-vm.conf")
        .unwrap(),
      "upstream private.apps.shared-5432-vm { server current; }"
    );
    assert_eq!(
      candidate.credentials.get("certificate"),
      Some(&Some(b"new".to_vec()))
    );
    assert_ne!(candidate, previous);
  }

  #[test]
  fn recovery_prunes_literal_http_collisions_with_deleted_upstreams() {
    // Model an accepted partial preparation: the literal URL and Unix location
    // rendered, while a typed target with that SAME URL host was unavailable.
    // Only the Unix dependency was actually prepared for this configuration.
    let mut committed = PreparedRule {
      site: Some("proxy_pass http://global.deleted-80-cargo/;\nproxy_pass http://unix--run-backend.sock/;".into()),
      stream: None,
      upstreams: vec![(
        PreparedUpstream {
          key: "unix--run-backend.sock".into(),
          content: "upstream unix--run-backend.sock { server unix:/run/backend.sock; }".into(),
        },
        NginxRuleKind::Site,
      )],
      files: Vec::new(),
      omitted_workload: false,
      invalid_dependency: None,
      resolution_error: None,
    };
    annotate_rule_dependencies(&mut committed).unwrap();
    let previous = StoreConfigSnapshot {
      sites: BTreeMap::from([
        ("retained.conf".into(), committed.site.unwrap()),
        (
          "global.deleted-80-cargo.conf".into(),
          "upstream global.deleted-80-cargo { server deleted; }".into(),
        ),
        (
          "unix--run-backend.sock.conf".into(),
          "upstream unix--run-backend.sock { server unix:/run/backend.sock; }"
            .into(),
        ),
        (
          "global.unavailable-80-cargo.conf".into(),
          "upstream global.unavailable-80-cargo { server unused; }".into(),
        ),
      ]),
      ..Default::default()
    };
    let prepared = vec![(
      "retained",
      PreparedRule {
        site: None,
        stream: None,
        upstreams: Vec::new(),
        files: Vec::new(),
        omitted_workload: false,
        invalid_dependency: None,
        resolution_error: Some(IoError::other("Lookup", "unavailable")),
      },
    )];
    let candidate = materialize_rebuild(&prepared, &previous, &BTreeSet::new());
    assert_eq!(
      candidate.sites.get("retained.conf"),
      previous.sites.get("retained.conf")
    );
    assert_eq!(
      candidate.sites.get("unix--run-backend.sock.conf"),
      previous.sites.get("unix--run-backend.sock.conf")
    );
    // Literal URL hosts never own generated dependencies. A declared upstream
    // omitted from the committed rule must not resurrect another rule's file.
    assert!(!candidate.sites.contains_key("global.deleted-80-cargo.conf"));
    assert!(
      !candidate
        .sites
        .contains_key("global.unavailable-80-cargo.conf")
    );
  }

  #[test]
  fn prepared_dependency_annotations_are_deterministic_and_kind_scoped() {
    let upstream = |key: &str, kind| {
      (
        PreparedUpstream {
          key: key.into(),
          content: String::new(),
        },
        kind,
      )
    };
    let mut prepared = PreparedRule {
      site: Some("HTTP config".into()),
      stream: Some("stream config".into()),
      upstreams: vec![
        upstream("z", NginxRuleKind::Site),
        upstream("stream", NginxRuleKind::Stream),
        upstream("a", NginxRuleKind::Site),
        upstream("z", NginxRuleKind::Site),
      ],
      files: Vec::new(),
      omitted_workload: false,
      invalid_dependency: None,
      resolution_error: None,
    };
    annotate_rule_dependencies(&mut prepared).unwrap();
    assert_eq!(
      prepared.site.as_deref(),
      Some("# ncproxy-upstreams: [\"a\",\"z\"]\nHTTP config")
    );
    assert_eq!(
      prepared.stream.as_deref(),
      Some("# ncproxy-upstreams: [\"stream\"]\nstream config")
    );
  }

  #[test]
  fn retention_never_guesses_dependencies_without_valid_annotation() {
    for config in [
      "proxy_pass http://collision/;",
      "# ncproxy-upstreams: invalid\nproxy_pass http://collision/;",
      "# unrelated\n# ncproxy-upstreams: [\"collision\"]\nproxy_pass http://collision/;",
    ] {
      let previous = BTreeMap::from([
        ("retained.conf".into(), config.into()),
        (
          "collision.conf".into(),
          "upstream collision { server deleted; }".into(),
        ),
      ]);
      let mut candidate = BTreeMap::new();
      retain_rule_files("retained", &previous, &mut candidate);
      assert_eq!(
        candidate.get("retained.conf"),
        previous.get("retained.conf")
      );
      assert!(!candidate.contains_key("collision.conf"));
    }
  }

  #[ntex::test]
  async fn stale_recovery_generation_does_not_touch_configuration() {
    let state = test_state("unused");
    let generation = state.accepted_rules.lock().await.generation;
    // Successful callbacks publish while holding the configuration lock.
    {
      let _config = state.config_lock.lock().await;
      state.accepted_rules.lock().await.remove("changed");
    }
    // Empty preparation performs no I/O; rejecting this generation must happen
    // before touching the deliberately nonexistent store directory.
    let error = rebuild_rules(&[], generation, &state, &mut BTreeSet::new())
      .await
      .unwrap_err();
    assert_eq!(error.inner.kind(), std::io::ErrorKind::Interrupted);
    assert_eq!(error.context.as_deref(), Some("Proxy recovery"));
  }

  #[ntex::test]
  async fn unchanged_recovery_skips_commit_and_reload_without_losing_retry() {
    use futures::StreamExt;

    for failure in [None, Some(IoError::other("Lookup", "unavailable"))] {
      let should_retry = failure.is_some();
      let (sender, mut reloads) = futures::channel::mpsc::unbounded();
      let emitter = crate::models::EventEmitter(Arc::new(sender));
      let result = finish_rebuild(
        false,
        async { panic!("unchanged configuration must not run a transaction") },
        &emitter,
        failure,
      )
      .await;
      assert_eq!(result.is_err(), should_retry);
      drop(emitter);
      assert!(reloads.next().await.is_none());
    }
  }

  #[ntex::test]
  async fn unchanged_config_still_detects_missing_or_wrong_enabled_links() {
    let test_dir = TestDir::new();
    let store = Store::isolated(test_dir.path().to_str().unwrap());
    store
      .write_conf_file("rule", "server {}", &NginxRuleKind::Site)
      .await
      .unwrap();
    let snapshot = store.snapshot_config(&[]).await.unwrap();
    assert!(store.config_links_match(&snapshot).await.unwrap());
    let enabled = test_dir.path().join("sites-enabled/rule.conf");
    std::fs::remove_file(&enabled).unwrap();
    assert!(!store.config_links_match(&snapshot).await.unwrap());
    std::os::unix::fs::symlink("wrong-target", &enabled).unwrap();
    assert!(!store.config_links_match(&snapshot).await.unwrap());
    assert_eq!(store.snapshot_config(&[]).await.unwrap(), snapshot);
  }

  #[ntex::test]
  async fn tls_reconciliation_hidden_listener_still_checks_workloads() {
    let state = test_state("unused");
    for (target, omission) in [
      (serde_json::json!({"UnixPath": "/unused.sock"}), false),
      (serde_json::json!({"Key": "invalid", "Port": 443}), true),
    ] {
      let rule = serde_json::from_value(serde_json::json!({
        "Rules": [{
          "Network": "Local", "Ssl": "unreachable",
          "Locations": [{"Path": "/", "Target": target}]
        }]
      }))
      .unwrap();
      let mut retry = Some(IoError::other("Secret", "unreachable"));
      let mut omitted_workload = false;
      let prepared = render_rule(
        "route",
        &rule,
        &state,
        &mut BTreeMap::new(),
        &mut retry,
        &mut omitted_workload,
      )
      .await
      .unwrap();
      assert_eq!(omitted_workload, omission);
      assert!(retry.is_some());
      assert!(prepared.files.is_empty() && prepared.upstreams.is_empty());
      let site = prepared.site.unwrap();
      assert!(site.contains("ssl_reject_handshake on;"));
      assert!(!site.contains("proxy_pass "));
    }
  }

  #[ntex::test]
  async fn tls_reconciliation_destroy_blocks_all_uses_of_a_secret() {
    let rule = serde_json::from_value(serde_json::json!({
      "Rules": [{
        "Network": "Local", "Domain": "api.test",
        "Locations": [
          {"Path": "/", "Target": {"Url": "http://public.test"}},
          {"Path": "/private", "Target": {"Key": "invalid", "Port": 443, "Ssl": "removed"}}
        ]
      }, {
        "Network": "Local", "Domain": "tls.test", "Ssl": "removed",
        "Locations": [{"Path": "/", "Target": {"Url": "http://hidden.test"}}]
      }, {
        "Network": "Local", "Domain": "verified.test",
        "Ssl": {"Certificate": "/self.crt", "CertificateKey": "/self.key",
                "CertificateClient": "/client-ca.crt", "VerifyClient": true},
        "Locations": []
      }, {
        "Network": "Local", "Protocol": "Tcp", "Port": 8443, "Ssl": "removed",
        "Target": {"UnixPath": "/unused.sock"}
      }]
    }))
    .unwrap();
    // The Destroy event settles the secret lookup. An unusable workload key
    // on the same location must not mask that invalidation.
    let state = test_state("unused");
    state
      .accepted_rules
      .lock()
      .await
      .pending_secret_deletions
      .insert("removed".to_owned());
    let prepared = prepare_rule("routes", &rule, &state).await.unwrap();
    assert!(prepared.invalid_dependency.is_some());
    assert!(prepared.resolution_error.is_none());
    assert!(prepared.files.is_empty());
    assert!(prepared.upstreams.is_empty());
    assert!(prepared.stream.is_none());
    let site = prepared.site.unwrap();
    assert!(site.contains("location /private { return 503; }"));
    assert!(site.contains("proxy_pass http://public.test/;"));
    assert!(site.contains("ssl_reject_handshake on;"));
    let serving = site.split("server_name verified.test;").nth(1).unwrap();
    assert!(serving.contains("ssl_certificate         /self.crt;"));
    assert!(serving.contains("ssl_certificate_key     /self.key;"));
    assert!(serving.contains("ssl_client_certificate  /client-ca.crt;"));
    assert!(serving.contains("ssl_verify_client       on;"));
    assert!(!site.contains("hidden.test"));
    assert_eq!(site.matches("proxy_pass ").count(), 1);
  }

  #[ntex::test]
  async fn stream_preparation_honors_tcp_and_udp_protocols() {
    let state = test_state("unused");
    for (protocol, tls, listener) in [
      ("Tcp", false, "listen 127.0.0.1:9000;"),
      ("Udp", false, "listen 127.0.0.1:9000 udp;"),
      ("Tcp", true, "listen 127.0.0.1:9000 ssl;"),
    ] {
      let ssl = tls.then(|| {
        serde_json::json!({
          "Certificate": "/unused/server.crt",
          "CertificateKey": "/unused/server.key",
        })
      });
      let rule: ResourceProxyRule = serde_json::from_value(serde_json::json!({
        "Rules": [{
          "Network": "Local",
          "Protocol": protocol,
          "Ssl": ssl,
          "Port": 9000,
          "Target": {"UnixPath": "/unused/upstream.sock"},
        }],
      }))
      .unwrap();
      let prepared = prepare_rule("stream", &rule, &state).await.unwrap();
      let stream = prepared.stream.unwrap();
      let listeners = stream
        .lines()
        .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|line| line.starts_with("listen "))
        .collect::<Vec<_>>();
      assert_eq!(listeners, vec![listener]);
      assert_eq!(stream.contains("ssl_certificate "), tls);
      assert!(prepared.files.is_empty());
      assert!(prepared.site.is_none());
      assert_eq!(prepared.upstreams.len(), 1);
    }
  }

  #[ntex::test]
  async fn stream_preparation_rejects_udp_tls() {
    let state = test_state("unused");
    let rule: ResourceProxyRule = serde_json::from_value(serde_json::json!({
      "Rules": [{
        "Network": "Local",
        "Protocol": "Udp",
        "Port": 9000,
        "Target": {"UnixPath": "/unused/upstream.sock"},
        "Ssl": {
          "Certificate": "/unused/server.crt",
          "CertificateKey": "/unused/server.key",
        },
      }],
    }))
    .unwrap();
    let error = prepare_rule("stream", &rule, &state)
      .await
      .err()
      .expect("UDP with TLS must be rejected before preparing a candidate");
    assert_eq!(error.inner.kind(), std::io::ErrorKind::InvalidInput);
    assert!(error.to_string().contains("TLS is not supported for UDP"));
  }

  #[ntex::test]
  async fn rejected_transaction_restores_all_credentials_and_removes_new_files()
  {
    let test_dir = TestDir::new();
    let state = test_state(test_dir.path().to_str().unwrap());
    std::fs::create_dir(test_dir.path().join("secrets")).unwrap();
    let mut files = Vec::new();
    for suffix in ["cert", "key", "ca", "pem"] {
      let path = test_dir.path().join(format!("secrets/accepted.{suffix}"));
      // Snapshots preserve bytes, including content that is not UTF-8.
      std::fs::write(&path, [0xff, 0, 42]).unwrap();
      files.push(PreparedFile {
        path: path.to_str().unwrap().to_owned(),
        data: "invalid candidate credentials".to_owned(),
      });
      files.push(PreparedFile {
        path: test_dir
          .path()
          .join(format!("secrets/new.{suffix}"))
          .to_str()
          .unwrap()
          .to_owned(),
        data: "new candidate credentials".to_owned(),
      });
    }
    state
      .store
      .write_conf_file("rule", "accepted", &NginxRuleKind::Site)
      .await
      .unwrap();
    let prepared = PreparedRule {
      site: Some("rejected".to_owned()),
      stream: None,
      upstreams: Vec::new(),
      files,
      omitted_workload: false,
      invalid_dependency: None,
      resolution_error: None,
    };
    let paths = prepared
      .files
      .iter()
      .map(|file| file.path.as_str())
      .collect::<Vec<_>>();
    let before = state.store.snapshot_config(&paths).await.unwrap();
    let result = config_transaction(&state.store, &paths, || async {
      apply_prepared_rule("rule", &prepared, &state).await?;
      Err(IoError::invalid_data(
        "candidate",
        "TLS validation rejected",
      ))
    })
    .await;
    assert!(
      result
        .unwrap_err()
        .to_string()
        .contains("TLS validation rejected")
    );
    assert_eq!(state.store.snapshot_config(&paths).await.unwrap(), before);
  }

  #[ntex::test]
  async fn partial_credential_write_restores_earlier_writes() {
    let test_dir = TestDir::new();
    let state = test_state(test_dir.path().to_str().unwrap());
    let old_path = test_dir.path().join("accepted.cert");
    let new_path = test_dir.path().join("new.ca");
    let failed_path = test_dir.path().join("missing-parent/new.key");
    std::fs::write(&old_path, "accepted certificate").unwrap();
    let prepared = PreparedRule {
      site: None,
      stream: None,
      upstreams: Vec::new(),
      omitted_workload: false,
      invalid_dependency: None,
      resolution_error: None,
      files: [old_path, new_path, failed_path]
        .into_iter()
        .map(|path| PreparedFile {
          path: path.to_str().unwrap().to_owned(),
          data: "candidate".to_owned(),
        })
        .collect(),
    };
    let paths = prepared
      .files
      .iter()
      .map(|file| file.path.as_str())
      .collect::<Vec<_>>();
    let before = state.store.snapshot_config(&paths).await.unwrap();
    let result = config_transaction(&state.store, &paths, || async {
      apply_prepared_rule("rule", &prepared, &state).await
    })
    .await;
    assert!(result.is_err());
    assert_eq!(state.store.snapshot_config(&paths).await.unwrap(), before);
  }

  #[ntex::test]
  async fn credential_rollback_continues_after_one_restore_failure() {
    let test_dir = TestDir::new();
    let store = Store::isolated(test_dir.path().to_str().unwrap());
    let blocked = test_dir.path().join("a-blocked");
    let old = test_dir.path().join("b-existing.cert");
    let new = test_dir.path().join("c-new.key");
    std::fs::write(&old, "accepted").unwrap();
    store
      .write_conf_file("rule", "accepted", &NginxRuleKind::Site)
      .await
      .unwrap();
    let paths = [
      blocked.to_str().unwrap(),
      old.to_str().unwrap(),
      new.to_str().unwrap(),
    ];
    let result = config_transaction(&store, &paths, || async {
      // An inaccessible path must not prevent rollback of other files.
      std::fs::create_dir(&blocked)?;
      std::fs::write(&old, "candidate")?;
      std::fs::write(&new, "candidate")?;
      store
        .write_conf_file("rule", "candidate", &NginxRuleKind::Site)
        .await?;
      Err(IoError::invalid_data("candidate", "rejected"))
    })
    .await;
    assert!(result.unwrap_err().to_string().contains("rollback failed"));
    assert_eq!(std::fs::read_to_string(&old).unwrap(), "accepted");
    assert!(!new.exists());
    assert_eq!(
      store.snapshot_config(&[]).await.unwrap().sites["rule.conf"],
      "accepted"
    );
  }

  #[test]
  fn http_access_logging_requires_target_opt_in() {
    let cases = [
      (
        serde_json::json!({"Key": "app.global.c", "Port": 80}),
        false,
      ),
      (
        serde_json::json!({"Key": "app.global.c", "Port": 80, "EnableLogging": false}),
        false,
      ),
      (
        serde_json::json!({"Key": "app.global.c", "Port": 80, "EnableLogging": true}),
        true,
      ),
      (serde_json::json!({"Url": "http://example.test"}), false),
      (serde_json::json!({"UnixPath": "/run/app.sock"}), false),
    ];
    let locations = cases
      .iter()
      .enumerate()
      .map(|(index, (target, _))| {
        let location: ProxyHttpLocation =
          serde_json::from_value(serde_json::json!({
            "Path": format!("/route-{index}/"),
            "Target": target,
          }))
          .unwrap();
        let mut rendered: LocationTemplate =
          serde_json::from_value(serde_json::json!({
            "path": location.path,
            "enable_logging": false,
            "upstream_key": "http://upstream",
            "upstream_path": "/",
          }))
          .unwrap();
        apply_location_options(&mut rendered, &location);
        rendered
      })
      .collect::<Vec<_>>();
    let output = HTTP_TEMPLATE
      .compile(&liquid::object!({
        "key": "logging-test",
        "listen": "127.0.0.1:80",
        "state_dir": "/tmp/ncproxy",
        "locations": locations,
        "hide_upstream": false,
      }))
      .unwrap();
    for (index, (_, enabled)) in cases.iter().enumerate() {
      let marker = format!("location /route-{index}/ {{");
      let block = output
        .split_once(&marker)
        .unwrap()
        .1
        .split_once('}')
        .unwrap()
        .0;
      let directive = if *enabled {
        "access_log /tmp/ncproxy/log/access.log http_basic;"
      } else {
        "access_log off;"
      };
      assert!(block.contains(directive), "{block}");
      assert_eq!(block.matches("access_log ").count(), 1);
    }
  }

  #[test]
  fn supervision_rejects_invalid_pids_and_unrelated_master_titles() {
    for invalid in ["", "-1", "0", "1", "not-a-pid", "4294967296"] {
      assert!(parse_pid(invalid).is_err(), "{invalid}");
    }
    assert_eq!(parse_pid(" 42\n").unwrap(), 42);
    let conf = "/var/lib/ncproxy/nginx.conf";
    assert!(is_master_title(
      b"nginx: master process nginx -c /var/lib/ncproxy/nginx.conf",
      conf,
    ));
    for title in [
      &b"nginx: worker process"[..],
      &b"unrelated -c /var/lib/ncproxy/nginx.conf"[..],
      &b"nginx: master process nginx -c /other/nginx.conf"[..],
      &b"nginx: master process nginx -c /var/lib/ncproxy/nginx.conf.bak"[..],
    ] {
      assert!(!is_master_title(title, conf));
    }
  }

  #[test]
  fn supervision_parses_proc_identity_without_confusing_comm_parentheses() {
    let stat = format!("42 (worker (init)) S 7 {} 12345", "0 ".repeat(17));
    assert_eq!(parse_process_stat(&stat).unwrap(), (7, 12345, 'S'));
    assert!(parse_process_stat("42 (nginx) S 7").is_err());
    assert!(parse_process_stat("42 nginx S 7").is_err());
  }

  #[test]
  fn supervision_rejects_initializing_exiting_and_dead_workers() {
    assert!(serving_worker(7, 'S', b"nginx: worker process\0\0", 7));
    assert!(!serving_worker(8, 'S', b"nginx: worker process", 7));
    for state in ['Z', 'X', 'x', 'T', 't', '?'] {
      assert!(!serving_worker(7, state, b"nginx: worker process", 7));
    }
    for title in [
      &b"nginx: worker process is shutting down"[..],
      &b"nginx: master process nginx -c /nginx.conf"[..],
      &b"nginx: cache manager process"[..],
    ] {
      assert!(!serving_worker(7, 'S', title, 7));
    }
  }

  #[test]
  fn supervision_changes_only_the_unique_health_generation() {
    let conf = format!(
      "# keep {GENERATION}\n  {HEALTH_MARKER}{GENERATION}\\n\";\n# unchanged\n"
    );
    let changed = replace_health_generation(&conf, NEXT_GENERATION).unwrap();
    assert_eq!(health_generation(&changed).unwrap(), NEXT_GENERATION);
    assert!(changed.starts_with(&format!("# keep {GENERATION}\n")));
    assert!(changed.ends_with("# unchanged\n"));
    assert!(replace_health_generation("no marker", NEXT_GENERATION).is_err());
    assert!(
      replace_health_generation(&conf.repeat(2), NEXT_GENERATION).is_err()
    );
    assert!(health_generation(&format!("{HEALTH_MARKER}bad\\n\";")).is_err());
  }

  #[test]
  fn supervision_requires_a_complete_response_from_the_requested_generation() {
    let response = format!(
      "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\nncproxy-health 42 {GENERATION}\n"
    );
    assert_eq!(
      parse_health_response(response.as_bytes(), GENERATION).unwrap(),
      42
    );
    // A newly respawned PID running old configuration cannot prove reload.
    assert!(
      parse_health_response(response.as_bytes(), NEXT_GENERATION).is_err()
    );
    assert!(
      parse_health_response(response.trim_end().as_bytes(), GENERATION)
        .is_err()
    );
    assert!(
      parse_health_response(
        response.replace("200 OK", "503 Unavailable").as_bytes(),
        GENERATION,
      )
      .is_err()
    );
    assert!(
      parse_health_response(
        response
          .replace("ncproxy-health 42", "ncproxy-health -1")
          .as_bytes(),
        GENERATION,
      )
      .is_err()
    );
    assert!(
      parse_health_response(
        response
          .replace("ncproxy-health", "some-other-server")
          .as_bytes(),
        GENERATION,
      )
      .is_err()
    );
  }

  static NEXT_TEST_DIR: AtomicU64 = AtomicU64::new(0);

  struct TestDir(PathBuf);

  impl TestDir {
    fn new() -> Self {
      let id = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
      let path = std::env::temp_dir()
        .join(format!("ncproxy-config-test-{}-{id}", std::process::id()));
      for dir in [
        "sites-available",
        "sites-enabled",
        "streams-available",
        "streams-enabled",
      ] {
        std::fs::create_dir_all(path.join(dir)).unwrap();
      }
      Self(path)
    }

    fn path(&self) -> &Path {
      &self.0
    }
  }

  impl Drop for TestDir {
    fn drop(&mut self) {
      let _ = std::fs::remove_dir_all(&self.0);
    }
  }

  #[test]
  fn fence_lock_remains_held_by_a_duplicate_descriptor() {
    let dir = TestDir::new();
    let path = dir.path().join("fence");
    let path = path.to_str().unwrap();
    let locked = open_lock(path).unwrap();
    assert!(lock_exclusive(&locked).unwrap());
    let duplicate = locked.try_clone().unwrap();
    let other = open_lock(path).unwrap();
    assert!(!lock_exclusive(&other).unwrap());
    let pid = std::process::id();
    let (_, started, _) = read_process_stat(pid).unwrap().unwrap();
    assert!(master_holds_fence((pid, started), &other).unwrap());
    drop(locked);
    assert!(!lock_exclusive(&other).unwrap());
    drop(duplicate);
    assert!(lock_exclusive(&other).unwrap());
  }

  #[test]
  fn isolated_runtime_keeps_fences_pending_and_pid_paths_separate() {
    let first_dir = TestDir::new();
    let second_dir = TestDir::new();
    let first = Store::isolated(first_dir.path().to_str().unwrap());
    let second = Store::isolated(second_dir.path().to_str().unwrap());
    let _first_fences = admit_fences(&first).unwrap().unwrap();
    let _second_fences = admit_fences(&second).unwrap().unwrap();
    begin_nginx_operation(&first).unwrap();
    begin_nginx_operation(&second).unwrap();
    finish_nginx_operation(&second).unwrap();
    require_no_pending(&second).unwrap();
    assert!(require_no_pending(&first).is_err());

    fs::write(nginx_pid_path(&first), "invalid").unwrap();
    assert!(nginx_master(&first).is_err());
    assert_eq!(nginx_master(&second).unwrap(), None);
    let command = nginx_command(&[], &second);
    assert!(command.as_std().get_args().any(|arg| {
      arg == format!("pid {}/nginx.pid;", second.run_dir).as_str()
    }));
    assert_eq!(Store::new("unused").run_dir, "/run");
  }

  fn reload_output(success: bool) -> std::process::Output {
    use std::os::unix::process::ExitStatusExt;
    std::process::Output {
      status: std::process::ExitStatus::from_raw(if success { 0 } else { 256 }),
      stdout: Vec::new(),
      stderr: b"reload rejected".to_vec(),
    }
  }

  #[ntex::test]
  async fn completed_main_config_validation_releases_admission() {
    for previous in [None, Some("previous generation")] {
      for accepted in [false, true] {
        let dir = TestDir::new();
        let store = Store::isolated(dir.path().to_str().unwrap());
        drop(admit_fences(&store).unwrap());
        begin_config_operation(&store).unwrap();
        let conf = gen_conf_path(&store.dir);
        fs::write(&conf, "candidate").unwrap();
        let result = finish_config_validation(&store, previous, async {
          Ok(reload_output(accepted))
        })
        .await
        .unwrap();
        assert_eq!(result.is_ok(), accepted);
        assert_eq!(initial_configuration_ready(Ok(result)).unwrap(), accepted);
        assert_eq!(
          fs::read_to_string(conf).unwrap(),
          if accepted {
            "candidate"
          } else {
            previous.unwrap_or("candidate")
          }
        );
        require_no_pending(&store).unwrap();
        assert!(admit_fences(&store).unwrap().is_some());
      }
    }
  }

  #[ntex::test]
  async fn uncertain_main_config_validation_keeps_both_markers() {
    for cancelled in [false, true] {
      let dir = TestDir::new();
      let store = Store::isolated(dir.path().to_str().unwrap());
      begin_config_operation(&store).unwrap();
      let conf = gen_conf_path(&store.dir);
      fs::write(&conf, "candidate").unwrap();
      if cancelled {
        let mut operation = Box::pin(finish_config_validation(
          &store,
          Some("old"),
          futures::future::pending::<IoResult<std::process::Output>>(),
        ));
        assert!(futures::poll!(operation.as_mut()).is_pending());
        drop(operation);
      } else {
        assert!(
          finish_config_validation(&store, Some("old"), async {
            Err(IoError::other("exec", "validation timed out"))
          })
          .await
          .is_err()
        );
      }
      assert_eq!(fs::read_to_string(conf).unwrap(), "candidate");
      assert!(dir.path().join(STATE_CONFIG_PENDING).exists());
      assert!(dir.path().join(STATE_PENDING).exists());
      assert!(admit_fences(&store).is_err());
    }
  }

  #[test]
  fn initial_configuration_does_not_tolerate_uncertain_validation() {
    let error = initial_configuration_ready(Err(IoError::other(
      "nginx validation",
      "unknown validator outcome",
    )))
    .unwrap_err();
    assert!(error.to_string().contains("validator outcome"));
  }

  #[test]
  fn recovery_requires_restored_files_to_sync_before_clearing_markers() {
    let dir = TestDir::new();
    let path = dir.path().to_str().unwrap();
    let store = Store::isolated(path);
    begin_config_operation(&store).unwrap();
    fs::write(gen_conf_path(path), "restored configuration").unwrap();
    fs::create_dir(dir.path().join("secrets")).unwrap();
    let credential = dir.path().join("secrets/restored.key");
    fs::write(&credential, "restored credential").unwrap();
    let enabled = dir.path().join("sites-enabled");
    fs::remove_dir(&enabled).unwrap();
    fs::write(&enabled, "not a directory").unwrap();
    assert!(recover_fences_in(path, path).is_err());
    assert!(dir.path().join(STATE_CONFIG_PENDING).exists());
    assert!(dir.path().join(GLOBAL_CONFIG_PENDING).exists());
    assert!(dir.path().join(STATE_PENDING).exists());
    assert!(admit_fences(&store).is_err());
    fs::remove_file(&enabled).unwrap();
    fs::create_dir(&enabled).unwrap();
    recover_fences_in(path, path).unwrap();
    require_no_pending(&store).unwrap();
    assert_eq!(
      fs::read_to_string(credential).unwrap(),
      "restored credential"
    );
    assert_eq!(
      fs::read_to_string(gen_conf_path(path)).unwrap(),
      "restored configuration"
    );
    assert!(admit_fences(&store).unwrap().is_some());
  }

  #[test]
  fn recovery_accepts_an_empty_state_directory() {
    let dir = TestDir::new();
    for name in [
      "sites-available",
      "sites-enabled",
      "streams-available",
      "streams-enabled",
    ] {
      fs::remove_dir(dir.path().join(name)).unwrap();
    }
    let path = dir.path().to_str().unwrap();
    recover_fences_in(path, path).unwrap();
    let store = Store::isolated(path);
    require_no_pending(&store).unwrap();
    assert!(admit_fences(&store).unwrap().is_some());
  }

  #[ntex::test]
  async fn failed_main_config_restore_or_sync_keeps_config_pending() {
    for restore in [false, true] {
      let dir = TestDir::new();
      let store = Store::isolated(dir.path().to_str().unwrap());
      begin_config_operation(&store).unwrap();
      if restore {
        fs::create_dir(gen_conf_path(&store.dir)).unwrap();
      } else {
        fs::remove_dir(dir.path().join("sites-enabled")).unwrap();
      }
      assert!(
        finish_config_validation(&store, Some("old"), async {
          Ok(reload_output(false))
        })
        .await
        .is_err()
      );
      assert!(dir.path().join(STATE_CONFIG_PENDING).exists());
      assert!(!dir.path().join(STATE_PENDING).exists());
      assert!(admit_fences(&store).is_err());
    }
  }

  #[test]
  fn unsettled_operations_preserve_original_and_verification_errors() {
    for verification_error in [false, true] {
      let dir = TestDir::new();
      let store = Store::isolated(dir.path().to_str().unwrap());
      begin_nginx_operation(&store).unwrap();
      let error = finish_verified_operation(
        &store,
        Err(IoError::other("nginx", "original failure detail")),
        if verification_error {
          Err(IoError::other("procfs", "verification detail"))
        } else {
          Ok(false)
        },
      )
      .unwrap_err()
      .to_string();
      assert!(error.contains("failure detail"), "{error}");
      assert!(
        error.to_lowercase().contains(if verification_error {
          "verification detail"
        } else {
          "startup locks"
        }),
        "{error}"
      );
      assert!(require_no_pending(&store).is_err());
    }
  }

  #[ntex::test]
  async fn reaped_reload_outcomes_clear_pending_with_a_verified_master() {
    for (command_succeeded, ready) in
      [(false, false), (true, false), (true, true)]
    {
      let dir = TestDir::new();
      let store = Store::isolated(dir.path().to_str().unwrap());
      let result = reload_operation(
        &store,
        async { Ok(reload_output(command_succeeded)) },
        async {
          assert!(
            command_succeeded,
            "a failed signaler must not wait for workers"
          );
          if ready {
            Ok(())
          } else {
            Err(IoError::other("nginx health", "readiness timed out"))
          }
        },
        || Ok(true),
      )
      .await;
      assert_eq!(result.is_ok(), command_succeeded && ready);
      require_no_pending(&store).unwrap();
      // A later operation is admitted even after either known failure.
      begin_nginx_operation(&store).unwrap();
      finish_nginx_operation(&store).unwrap();
    }
  }

  #[ntex::test]
  async fn uncertain_reload_outcomes_preserve_pending() {
    let dir = TestDir::new();
    let store = Store::isolated(dir.path().to_str().unwrap());
    let result = reload_operation(
      &store,
      async { Err(IoError::other("exec", "command timed out")) },
      async { panic!("uncertain command must not wait for workers") },
      || panic!("uncertain command must not clear pending markers"),
    )
    .await;
    assert!(result.is_err());
    assert!(require_no_pending(&store).is_err());

    for unreadable in [false, true] {
      let dir = TestDir::new();
      let store = Store::isolated(dir.path().to_str().unwrap());
      let result = reload_operation(
        &store,
        async { Ok(reload_output(true)) },
        async { Err(IoError::other("nginx health", "readiness timed out")) },
        || {
          if unreadable {
            Err(IoError::other("nginx fence", "cannot verify master"))
          } else {
            Ok(false)
          }
        },
      )
      .await;
      assert!(result.is_err());
      assert!(require_no_pending(&store).is_err());
    }
  }

  #[ntex::test]
  async fn cancelled_reload_preserves_pending_before_and_after_signaling() {
    for command_reaped in [false, true] {
      let dir = TestDir::new();
      let store = Store::isolated(dir.path().to_str().unwrap());
      let mut operation = Box::pin(reload_operation(
        &store,
        async {
          if !command_reaped {
            futures::future::pending::<()>().await;
          }
          Ok(reload_output(true))
        },
        futures::future::pending::<IoResult<()>>(),
        || panic!("cancelled operation must not clear pending markers"),
      ));
      assert!(futures::poll!(operation.as_mut()).is_pending());
      drop(operation);
      assert!(require_no_pending(&store).is_err());
    }
  }

  #[ntex::test]
  async fn configuration_pending_covers_writes_validation_and_cancellation() {
    let dir = TestDir::new();
    let store = Store::isolated(dir.path().to_str().unwrap());
    let (written, wait) = futures::channel::oneshot::channel();
    let mut transaction = Box::pin(config_transaction(&store, &[], || async {
      assert!(require_no_pending(&store).is_err());
      store
        .write_conf_file("partial", "candidate", &NginxRuleKind::Site)
        .await?;
      // A completed subprocess must not clear the outer transaction.
      begin_nginx_operation(&store)?;
      finish_nginx_operation(&store)?;
      assert!(require_no_pending(&store).is_err());
      written.send(()).unwrap();
      futures::future::pending::<IoResult<()>>().await
    }));
    match futures::future::select(wait, transaction.as_mut()).await {
      futures::future::Either::Left((Ok(()), _)) => (),
      _ => panic!("transaction ended before its candidate was written"),
    }
    drop(transaction);
    assert!(require_no_pending(&store).is_err());
    assert!(admit_fences(&store).is_err());
  }

  #[ntex::test]
  async fn configuration_rollback_clears_only_completed_transactions() {
    let dir = TestDir::new();
    let store = Store::isolated(dir.path().to_str().unwrap());
    let result = config_transaction(&store, &[], || async {
      store
        .write_conf_file("candidate", "bad", &NginxRuleKind::Site)
        .await?;
      Err(IoError::other("candidate", "rejected"))
    })
    .await;
    assert!(result.is_err());
    require_no_pending(&store).unwrap();
    assert!(store.snapshot_config(&[]).await.unwrap().sites.is_empty());
    let result = config_transaction(&store, &[], || async {
      begin_nginx_operation(&store)?;
      Err(IoError::other("exec", "timeout"))
    })
    .await;
    assert!(result.unwrap_err().to_string().contains("rollback skipped"));
    assert!(require_no_pending(&store).is_err());
    assert!(dir.path().join(STATE_CONFIG_PENDING).exists());
  }

  #[test]
  fn failed_start_clears_pending_only_without_inherited_fences() {
    for inherited in [false, true] {
      let dir = TestDir::new();
      let store = Store::isolated(dir.path().to_str().unwrap());
      let fences = admit_fences(&store).unwrap().unwrap();
      let child = inherited.then(|| fences.0.try_clone().unwrap());
      begin_nginx_operation(&store).unwrap();
      settle_failed_start(&store, fences).unwrap();
      assert_eq!(require_no_pending(&store).is_err(), inherited);
      drop(child);
    }
  }

  #[test]
  fn admission_rejects_partial_locks_and_unidentified_holders() {
    for hold_global in [false, true] {
      let dir = TestDir::new();
      let store = Store::isolated(dir.path().to_str().unwrap());
      let (global, local) = admit_fences(&store).unwrap().unwrap();
      let held = if hold_global {
        drop(local);
        global
      } else {
        drop(global);
        local
      };
      assert!(
        admit_fences(&store)
          .unwrap_err()
          .to_string()
          .contains("different owners")
      );
      drop(held);
      assert!(admit_fences(&store).unwrap().is_some());
    }
    let dir = TestDir::new();
    let store = Store::isolated(dir.path().to_str().unwrap());
    let fences = admit_fences(&store).unwrap().unwrap();
    assert!(
      admit_fences(&store)
        .unwrap_err()
        .to_string()
        .contains("ownership is ambiguous")
    );
    fs::write(dir.path().join(STATE_START_FENCE), "incomplete").unwrap();
    assert!(
      admit_fences(&store)
        .unwrap_err()
        .to_string()
        .contains("incomplete or invalid")
    );
    drop(fences);
    fs::write(dir.path().join(GLOBAL_START_FENCE), "incomplete").unwrap();
    let error = admit_fences(&store).unwrap_err();
    assert!(
      error.inner.to_string().contains("global startup state"),
      "{error}"
    );
  }

  #[test]
  fn locks_reject_symlinks_hardlinks_and_shared_write_permissions() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = TestDir::new();
    let path = dir.path().join("lock");
    let link = dir.path().join("link");
    let file = open_lock(path.to_str().unwrap()).unwrap();
    symlink(&path, &link).unwrap();
    assert!(open_lock(link.to_str().unwrap()).is_err());
    fs::remove_file(&link).unwrap();
    fs::hard_link(&path, &link).unwrap();
    assert!(open_lock(path.to_str().unwrap()).is_err());
    fs::remove_file(link).unwrap();
    file
      .set_permissions(fs::Permissions::from_mode(0o660))
      .unwrap();
    assert!(open_lock(path.to_str().unwrap()).is_err());
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o777)).unwrap();
    let path = dir.path().to_str().unwrap();
    assert!(controller_locks_in(path, path).is_err());
  }

  #[test]
  fn recovery_preserves_unsafe_configuration_markers_until_corrected() {
    let dir = TestDir::new();
    let store = Store::isolated(dir.path().to_str().unwrap());
    let path = dir.path().to_str().unwrap();
    begin_config_operation(&store).unwrap();
    let marker = dir.path().join(STATE_CONFIG_PENDING);
    fs::remove_file(&marker).unwrap();
    std::os::unix::fs::symlink("missing", &marker).unwrap();
    assert!(recover_fences_in(path, path).is_err());
    assert!(fs::symlink_metadata(&marker).unwrap().is_symlink());
    assert!(require_no_pending(&store).is_err());
    fs::remove_file(marker).unwrap();
    recover_fences_in(path, path).unwrap();
    require_no_pending(&store).unwrap();
    assert!(admit_fences(&store).unwrap().is_some());
  }

  #[ntex::test]
  async fn failed_configuration_sync_keeps_startup_blocked() {
    let dir = TestDir::new();
    let store = Store::isolated(dir.path().to_str().unwrap());
    let result = config_transaction(&store, &[], || async {
      fs::remove_dir(dir.path().join("sites-enabled"))?;
      fs::write(dir.path().join("sites-enabled"), "broken directory")?;
      Ok(())
    })
    .await;
    assert!(result.is_err());
    assert!(require_no_pending(&store).is_err());
    assert!(admit_fences(&store).is_err());
  }

  #[ntex::test]
  async fn startup_preflight_preserves_unrelated_paths_without_launching() {
    let dir = TestDir::new();
    let store = Store::isolated(dir.path().to_str().unwrap());
    let fences = admit_fences(&store).unwrap().unwrap();
    fs::create_dir(nginx_pid_path(&store)).unwrap();
    assert!(start_with_fences(&store, fences).await.is_err());
    assert!(std::path::Path::new(&nginx_pid_path(&store)).is_dir());
    fs::remove_dir(nginx_pid_path(&store)).unwrap();
    let socket = dir.path().join("nginx-health.sock");
    fs::write(&socket, "keep").unwrap();
    assert!(ensure_started(&store).await.is_err());
    assert_eq!(fs::read_to_string(socket).unwrap(), "keep");
    require_no_pending(&store).unwrap();
  }

  #[ntex::test]
  async fn readiness_rejects_a_disappeared_master_without_probing() {
    let dir = TestDir::new();
    let store = Store::isolated(dir.path().to_str().unwrap());
    let error = wait_for_worker(&store, (42, 1), GENERATION, &[])
      .await
      .unwrap_err();
    assert!(
      error.inner.to_string().contains("master changed"),
      "{error}"
    );
    assert!(!managed_master_holds_fences(&store, (42, 1)).unwrap());
  }

  #[test]
  fn state_fence_rejects_legacy_and_incomplete_startup() {
    let dir = TestDir::new();
    let state_dir = dir.path().to_str().unwrap();
    let path = dir.path().join(STATE_START_FENCE);
    let mut fence = open_lock(path.to_str().unwrap()).unwrap();
    assert!(lock_exclusive(&fence).unwrap());
    std::fs::write(dir.path().join("nginx.conf"), "legacy").unwrap();
    assert!(prepare_state_fence(&mut fence, state_dir).is_err());
    assert!(read_fence(&mut fence).unwrap().is_empty());
    assert!(prepare_state_fence(&mut fence, state_dir).is_err());
    std::fs::remove_file(dir.path().join("nginx.conf")).unwrap();
    prepare_state_fence(&mut fence, state_dir).unwrap();
    assert_eq!(read_fence(&mut fence).unwrap(), FENCE_READY);
    write_fence(&mut fence, b"invalid", state_dir).unwrap();
    assert!(prepare_state_fence(&mut fence, state_dir).is_err());
    assert_eq!(read_fence(&mut fence).unwrap(), b"invalid");
    let pending = dir.path().join(STATE_PENDING);
    create_pending(pending.to_str().unwrap(), state_dir).unwrap();
    assert!(create_pending(pending.to_str().unwrap(), state_dir).is_err());
    assert!(pending.exists());
    assert!(require_no_pending_in(state_dir, state_dir).is_err());
    std::fs::remove_file(pending).unwrap();
    begin_nginx_operation_in(state_dir, state_dir).unwrap();
    assert!(require_no_pending_in(state_dir, state_dir).is_err());
    assert!(begin_nginx_operation_in(state_dir, state_dir).is_err());
    finish_nginx_operation_in(state_dir, state_dir).unwrap();
    require_no_pending_in(state_dir, state_dir).unwrap();
    create_pending(
      dir.path().join(GLOBAL_PENDING).to_str().unwrap(),
      state_dir,
    )
    .unwrap();
    assert!(require_no_pending_in(state_dir, state_dir).is_err());
  }

  #[test]
  fn recovery_preserves_fence_inodes_and_rejects_busy_or_unsafe_markers() {
    let dir = TestDir::new();
    std::fs::set_permissions(
      dir.path(),
      std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let path = dir.path().to_str().unwrap();
    let global_path = dir.path().join("ncproxy-nginx.fence");
    let local_path = dir.path().join(STATE_START_FENCE);
    let global = open_lock(global_path.to_str().unwrap()).unwrap();
    let local = open_lock(local_path.to_str().unwrap()).unwrap();
    let global_inode = global.metadata().unwrap().ino();
    let local_inode = local.metadata().unwrap().ino();
    assert!(lock_exclusive(&global).unwrap());
    assert!(recover_fences_in(path, path).is_err());
    drop(global);
    drop(local);

    let pending = dir.path().join(GLOBAL_PENDING);
    std::os::unix::fs::symlink("missing", &pending).unwrap();
    assert!(recover_fences_in(path, path).is_err());
    assert!(std::fs::symlink_metadata(&pending).unwrap().is_symlink());
    std::fs::remove_file(&pending).unwrap();

    // An error after global pending is durable stays fail-closed. Once the
    // unsafe local path is corrected, recovery can safely be retried.
    let local_pending = dir.path().join(STATE_PENDING);
    std::os::unix::fs::symlink("missing", &local_pending).unwrap();
    assert!(recover_fences_in(path, path).is_err());
    assert!(pending.is_file());
    assert!(require_no_pending_in(path, path).is_err());
    std::fs::remove_file(local_pending).unwrap();
    recover_fences_in(path, path).unwrap();
    assert_eq!(std::fs::metadata(&global_path).unwrap().ino(), global_inode);
    assert_eq!(std::fs::metadata(&local_path).unwrap().ino(), local_inode);
    assert_eq!(std::fs::read(global_path).unwrap(), FENCE_READY);
    assert_eq!(std::fs::read(local_path).unwrap(), FENCE_READY);
    require_no_pending_in(path, path).unwrap();

    let controllers = controller_locks_in(path, path).unwrap();
    assert!(controller_locks_in(path, path).is_err());
    drop(controllers);
    assert!(controller_locks_in(path, path).is_ok());
  }

  #[ntex::test]
  async fn stale_health_socket_cleanup_preserves_live_and_unrelated_paths() {
    let test_dir = TestDir::new();
    let state_dir = test_dir.path().to_str().unwrap();
    let path = test_dir.path().join("nginx-health.sock");
    let path_str = path.to_str().unwrap();

    // No socket is a normal first start.
    remove_stale_health_socket(state_dir).await.unwrap();
    confirm_health_socket_absent(path_str).unwrap();

    // A listener must never be unlinked merely because its PID file is absent.
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    assert!(remove_stale_health_socket(state_dir).await.is_err());
    assert!(path.exists());
    drop(listener);

    // Closing a Unix listener leaves the filesystem entry behind.
    remove_stale_health_socket(state_dir).await.unwrap();
    assert!(!path.exists());

    std::fs::write(&path, b"keep").unwrap();
    assert!(remove_stale_health_socket(state_dir).await.is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"keep");
    std::fs::remove_file(&path).unwrap();

    let target = test_dir.path().join("target");
    std::fs::write(&target, b"keep").unwrap();
    std::os::unix::fs::symlink(&target, &path).unwrap();
    assert!(remove_stale_health_socket(state_dir).await.is_err());
    assert!(std::fs::symlink_metadata(&path).unwrap().is_symlink());
    assert_eq!(std::fs::read(&target).unwrap(), b"keep");

    // ENOENT from connect can also mean a dangling replacement symlink.
    std::fs::remove_file(&target).unwrap();
    assert!(confirm_health_socket_absent(path_str).is_err());
    assert!(std::fs::symlink_metadata(&path).unwrap().is_symlink());
  }

  #[test]
  fn config_checks_isolate_the_pid_path_from_start_and_reload() {
    const CONF: &str = "/var/lib/ncproxy/nginx.conf";
    for (args, expected) in [
      (&["-t"][..], vec!["-t", "-g", "pid /dev/null;", "-c", CONF]),
      (&[][..], vec!["-g", "pid /run/nginx.pid;", "-c", CONF]),
      (
        &["-s", "reload"][..],
        vec!["-s", "reload", "-g", "pid /run/nginx.pid;", "-c", CONF],
      ),
    ] {
      let command = nginx_command(args, &Store::new("/var/lib/ncproxy"));
      let command = command.as_std();
      assert_eq!(command.get_program(), "nginx");
      let actual = command
        .get_args()
        .map(|arg| arg.to_str().unwrap())
        .collect::<Vec<_>>();
      assert_eq!(actual, expected);
      if args.is_empty() {
        let title = format!("nginx: master process nginx {}", actual.join(" "));
        assert!(is_master_title(title.as_bytes(), CONF));
      }
    }
    let rendered = CONF_TEMPLATE
      .compile(&liquid::object!({
        "nginx_dir": "/etc/nginx",
        "state_dir": "/tmp/ncproxy",
        "health_generation": GENERATION,
      }))
      .unwrap();
    assert!(
      !rendered
        .lines()
        .any(|line| line.trim_start().starts_with("pid "))
    );
  }

  #[ntex::test]
  async fn rejected_transaction_restores_all_previous_configs() {
    let test_dir = TestDir::new();
    let store = Store::isolated(test_dir.path().to_str().unwrap());
    store
      .write_conf_file("rule", "old site", &NginxRuleKind::Site)
      .await
      .unwrap();
    store
      .write_conf_file("rule", "old stream", &NginxRuleKind::Stream)
      .await
      .unwrap();
    store
      .write_conf_file("shared-upstream", "old upstream", &NginxRuleKind::Site)
      .await
      .unwrap();
    let before = store.snapshot_config(&[]).await.unwrap();

    let result = config_transaction(&store, &[], || async {
      store.replace_rule("rule", Some("new site"), None).await?;
      store
        .write_conf_file(
          "shared-upstream",
          "new upstream",
          &NginxRuleKind::Site,
        )
        .await?;
      Err(IoError::invalid_data("candidate", "rejected"))
    })
    .await;

    assert!(result.is_err());
    assert_eq!(store.snapshot_config(&[]).await.unwrap(), before);
  }

  #[ntex::test]
  async fn successful_update_removes_a_disappeared_rule_kind() {
    let test_dir = TestDir::new();
    let store = Store::isolated(test_dir.path().to_str().unwrap());
    store
      .write_conf_file("rule", "old site", &NginxRuleKind::Site)
      .await
      .unwrap();
    store
      .write_conf_file("rule", "old stream", &NginxRuleKind::Stream)
      .await
      .unwrap();

    config_transaction(&store, &[], || async {
      store.replace_rule("rule", Some("new site"), None).await
    })
    .await
    .unwrap();

    let snapshot = store.snapshot_config(&[]).await.unwrap();
    assert_eq!(snapshot.sites.get("rule.conf").unwrap(), "new site");
    assert!(!snapshot.streams.contains_key("rule.conf"));
    assert!(!test_dir.path().join("streams-enabled/rule.conf").exists());
  }

  #[ntex::test]
  async fn full_rebuild_removes_configs_absent_from_committed_state() {
    let test_dir = TestDir::new();
    let store = Store::isolated(test_dir.path().to_str().unwrap());
    store
      .write_conf_file("deleted-rule", "stale", &NginxRuleKind::Site)
      .await
      .unwrap();

    config_transaction(&store, &[], || async {
      store.clear_config().await?;
      store
        .write_conf_file("live-rule", "committed", &NginxRuleKind::Site)
        .await
    })
    .await
    .unwrap();

    let snapshot = store.snapshot_config(&[]).await.unwrap();
    assert!(!snapshot.sites.contains_key("deleted-rule.conf"));
    assert_eq!(snapshot.sites.get("live-rule.conf").unwrap(), "committed");
  }
}
