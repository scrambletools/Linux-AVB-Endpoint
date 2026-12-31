//! AVB in the App Sandbox, through the helper a user may install beside the app.

use std::sync::{Arc, PoisonError, RwLock};

use avb_helper::Helper;
pub use avb_helper::Unavailable;

static FOUND: RwLock<Option<Arc<Helper>>> = RwLock::new(None);

pub(crate) fn found() -> Option<Arc<Helper>> {
    FOUND.read().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Looks for the helper, which the crate then opens its devices through and reads the network's clock from.
///
/// It waits on the helper, so an app asks from a thread of its own, now and then.
pub fn find() -> Result<(), Unavailable> {
    if found().is_some_and(|helper| helper.is_there()) {
        return Ok(());
    }
    let looked = avb_helper::connect();
    let helper = looked.as_ref().ok().cloned();
    avb_net::broker::install(helper.clone().map(|helper| helper as _));
    *FOUND.write().unwrap_or_else(PoisonError::into_inner) = helper;
    looked.map(drop)
}
