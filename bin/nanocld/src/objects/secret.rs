use std::sync::atomic::Ordering;

use nanocl_error::http::HttpResult;
use nanocl_stubs::{
  secret::{Secret, SecretPartial, SecretUpdate},
  system::NativeEventAction,
};

use crate::{
  models::{SecretDb, SystemState},
  repositories::generic::*,
};

use super::generic::*;

// ncproxy resolves TLS references by name, including custom Secret kinds.
// Coalesce writes before publishing live events so a missed rotation or
// deletion is still visible on the next otherwise unchanged inventory.
fn mark_secret_changed(state: &SystemState) {
  state
    .inner
    .pending_observations
    .process_sync
    .store(true, Ordering::Relaxed);
}

impl ObjCreate for SecretDb {
  type ObjCreateIn = SecretPartial;
  type ObjCreateOut = Secret;

  async fn fn_create_obj(
    obj: &Self::ObjCreateIn,
    state: &SystemState,
  ) -> HttpResult<Self::ObjCreateOut> {
    let secret = SecretDb::create_from(obj, &state.inner.pool).await?;
    mark_secret_changed(state);
    let secret: Secret = secret.try_into()?;
    Ok(secret)
  }
}

impl ObjDelByPk for SecretDb {
  type ObjDelOut = Secret;
  type ObjDelOpts = ();

  async fn fn_del_obj_by_pk(
    pk: &str,
    _opts: &Self::ObjDelOpts,
    state: &SystemState,
  ) -> HttpResult<Self::ObjDelOut> {
    let secret = SecretDb::transform_read_by_pk(pk, &state.inner.pool).await?;
    SecretDb::del_by_pk(pk, &state.inner.pool).await?;
    mark_secret_changed(state);
    Ok(secret)
  }
}

impl ObjPatchByPk for SecretDb {
  type ObjPatchIn = SecretUpdate;
  type ObjPatchOut = Secret;

  fn get_patch_event() -> NativeEventAction {
    NativeEventAction::Update
  }

  async fn fn_patch_obj_by_pk(
    pk: &str,
    obj: &Self::ObjPatchIn,
    state: &SystemState,
  ) -> HttpResult<Self::ObjPatchOut> {
    let secret = SecretDb::update_pk(pk, obj, &state.inner.pool).await?;
    mark_secret_changed(state);
    Ok(secret.try_into()?)
  }
}
