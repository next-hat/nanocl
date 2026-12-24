use std::{
  io::{Error, Result},
  path::Path,
  process::Command,
};

/// Execute the git command to extract the hash of the current commit
/// and set it as an environment variable for the produced binary
pub fn set_env_git_commit_hash() -> Result<()> {
  let revision = Command::new("git")
    .args([
      "rev-parse",
      "HEAD",
      "--git-path",
      "HEAD",
      "--git-common-dir",
      "--symbolic-full-name",
      "HEAD",
    ])
    .output()
    .ok()
    .filter(|output| output.status.success())
    .and_then(|output| String::from_utf8(output.stdout).ok())
    .unwrap_or_default();
  let mut lines = revision.lines();
  let hash = lines.next().unwrap_or("<unknown>");
  println!("cargo:rustc-env=GIT_HASH={hash}");
  // A checkout changes HEAD, but a commit on the same branch changes only
  // its ref. Git resolves each path relative to the build script's directory.
  // A missing HEAD forces a retry if Git was temporarily unavailable.
  let head = lines.next().unwrap_or(".git/HEAD");
  println!("cargo:rerun-if-changed={head}");
  if let (Some(dir), Some(reference)) = (lines.next(), lines.next())
    && reference.starts_with("refs/")
  {
    let path = Path::new(dir).join(reference);
    if path.is_file() {
      println!("cargo:rerun-if-changed={}", path.display());
    } else {
      // A packed branch gets a new loose ref on the next commit.
      println!("cargo:rerun-if-changed={dir}/packed-refs");
      println!("cargo:rerun-if-changed={dir}/refs/heads");
    }
  }
  Ok(())
}

/// Set the target arch as an environment variable for the produced binary
pub fn set_env_target_arch() -> Result<()> {
  let arch = std::env::var("CARGO_CFG_TARGET_ARCH").map_err(Error::other)?;
  println!("cargo:rustc-env=TARGET_ARCH={arch}");
  Ok(())
}

/// Set the release channel as an environment variable for the produced binary
pub fn set_channel() -> Result<()> {
  println!("cargo:rerun-if-env-changed=NANOCL_CHANNEL");
  let default_channel = if cfg!(feature = "dev") {
    "nightly"
  } else {
    "stable"
  };
  let channel =
    std::env::var("NANOCL_CHANNEL").unwrap_or(default_channel.into());
  println!("cargo:rustc-env=CHANNEL={channel}");
  Ok(())
}

/// Function to generate a man page
#[cfg(feature = "build_tools")]
pub fn generate_man_page<'a>(
  name: &'a str,
  app: &'a clap::Command,
  dir: &str,
) -> Result<()> {
  let man = clap_mangen::Man::new(app.to_owned());
  let mut man_buffer: Vec<u8> = Default::default();
  man.render(&mut man_buffer)?;
  let out_dir = std::env::current_dir()?;
  std::fs::write(out_dir.join(format!("{dir}/{name}.1")), man_buffer)?;
  Ok(())
}
