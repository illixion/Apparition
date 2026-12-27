//! This program as the Apparition Store, without a window: `Apparition --store=login`, started by
//! the system (login_item.rs), or `--store=child`, started by the app.
//!
//! It is the app's own executable rather than the command line beside it so that macOS treats the
//! two as one: the Local Network permission, and an ad-hoc signed build's Keychain access, belong
//! to an executable's identity (docs/STORE.md, "A process of its own").

use apparition_core::api::DeviceStore;
use apparition_service::hosted::{Options, Run};
use apparition_service::process;

pub const LOGIN: &str = "--store=login";
pub const CHILD: &str = "--store=child";

/// Runs the Store if that is what this process was started for; its exit code once it ends.
pub fn run_if_asked() -> Option<i32> {
    let run = std::env::args().skip(1).find_map(|arg| match arg.as_str() {
        LOGIN => Some(Run::Login),
        CHILD => Some(Run::Child),
        _ => None,
    })?;
    let dir = apparition_service::hosted::store_dir();
    process::print_to_log(&dir);
    apparition_core::api::init();
    apparition_core::init_logging(&dir.join("store-core.log"), false);
    let mut options = Options::new(format!("Apparition on {}", apparition_core::relay::machine_name()));
    options.run = run;
    options.version = env!("CARGO_PKG_VERSION").into();
    // A Store in another folder, or kept off the network, is a test's: the companion isn't its business.
    let companion = run == Run::Login && options.lan && std::env::var_os("APPARITION_STORE_DIR").is_none();
    let ended = crate::runtime().block_on(process::serve(options, move |store| {
        companion.then(|| Stops(tokio::spawn(crate::companion::in_background(DeviceStore::default(), store.route.clone()))))
    }));
    if let Err(error) = &ended {
        process::note(error);
    }
    Some(if ended.is_ok() { 0 } else { 1 })
}

/// Ends a task when the Store stops.
struct Stops(tokio::task::JoinHandle<()>);

impl Drop for Stops {
    fn drop(&mut self) {
        self.0.abort();
    }
}
