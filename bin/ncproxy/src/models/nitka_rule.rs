use std::net::SocketAddr;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "PascalCase")]
pub(crate) struct HttpCargoRule {
  pub(crate) bind: SocketAddr,
  pub(crate) hostname: String,
  #[serde(default = "root_path")]
  pub(crate) path_prefix: String,
  pub(crate) target: HttpCargoTarget,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, tag = "Kind", rename_all_fields = "PascalCase")]
pub(crate) enum HttpCargoTarget {
  Cargo { key: String, port: u16 },
}

fn root_path() -> String {
  "/".to_owned()
}
