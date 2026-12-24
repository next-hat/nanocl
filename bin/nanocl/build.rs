use std::io::Result;

use nanocl_utils::build_tools::*;

#[cfg(feature = "man-pages")]
include!("./src/models/mod.rs");

fn main() -> Result<()> {
  set_env_target_arch()?;
  set_channel()?;
  set_env_git_commit_hash()?;

  #[cfg(feature = "man-pages")]
  {
    use clap::CommandFactory;

    println!("cargo:rerun-if-changed=src/models");
    println!("cargo:rerun-if-env-changed=NANOCL_MAN_DIR");
    let dir = std::env::var("NANOCL_MAN_DIR")
      .unwrap_or_else(|_| "./target/man".to_owned());
    std::fs::create_dir_all(&dir)?;
    clap_mangen::generate_to(Cli::command(), &dir)?;
  }
  Ok(())
}
