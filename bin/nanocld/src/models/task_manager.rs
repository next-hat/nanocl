use std::{collections::HashMap, sync::Arc};

use futures_util::lock::Mutex;
use tokio::task::JoinHandle;

use nanocl_error::io::IoResult;

use nanocl_stubs::system::NativeEventAction;

#[derive(Clone)]
pub struct ObjTask {
  pub kind: NativeEventAction,
  pub fut: Arc<Mutex<Option<JoinHandle<IoResult<()>>>>>,
}

#[derive(Clone, Default)]
pub struct TaskManager {
  pub tasks: Arc<Mutex<HashMap<String, ObjTask>>>,
}
