//! The Apparition Store, on every desktop OS: what an agent or another computer drives to build,
//! deploy and debug apps (MCP at `/mcp`, deploys at `/api/service/v1/deploy`), on a loopback port
//! with a token of its own. Nothing outside this computer reaches that port:
//!
//! - Other computers come through the companion's encrypted channel, once the person pairs them
//!   and allows developer access (`core/src/companion_channel.rs`, the `developer` grant). The
//!   companion adds this token to what they send.
//! - Agents here run `apparition mcp`, which reads the port and token from `developer.json` in
//!   the Store's folder (readable only by this user, gone when the Store stops).
//!
//! On a Mac it also builds with Xcode (`apparition build`, queued by the Store). On Windows and
//! Linux there is no Xcode: builds come from xtool (or a Mac) as IPAs, through `apparition deploy`.

use std::sync::{Arc, OnceLock};

use apparition_core::companion_channel::DeveloperRoute;
use apparition_service::supervise::Supervisor;
use tauri::Manager;

static STORE: OnceLock<Arc<Supervisor>> = OnceLock::new();

/// The running Store, once it is up.
pub fn route() -> Option<DeveloperRoute> {
    STORE.get()?.route()
}

/// Gets the Store going, and keeps the companion and the Developer tab on the running one: its
/// token, and maybe its port, change each time it starts.
pub fn setup(app: &tauri::AppHandle) {
    let store = app.state::<crate::host::ServiceHost>().0.clone();
    let _ = STORE.set(store.clone());
    let app = app.clone();
    let mut routes = store.routes();
    tauri::async_runtime::spawn(async move {
        while routes.changed().await.is_ok() {
            let route = routes.borrow_and_update().clone();
            match &route {
                Some(route) => tracing::info!("Store: running on port {}", route.address.port()),
                None => tracing::info!("Store: not running"),
            }
            app.state::<Arc<crate::companion::CompanionState>>().offer_developer(route.clone()).await;
            // Only if the tab talks to this computer's Store already: it may be on another Mac's.
            let service = app.state::<crate::service::BuildService>();
            if let Some(route) = route.filter(|_| service.local_base().is_some())
                && let Err(error) = service.adopt_local(route.address.port(), route.token).await {
                tracing::warn!("Store: the Developer tab didn't reach it: {}", crate::applog::scrub(&error));
            }
        }
    });
    tauri::async_runtime::spawn(async move {
        if let Err(error) = store.ensure().await {
            tracing::warn!("Store: didn't start: {}", crate::applog::scrub(&error));
        }
        store.follow().await;
    });
}
