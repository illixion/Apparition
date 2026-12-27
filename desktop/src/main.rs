//! Apparition, the desktop app: a guided installer over the same core the command line uses
//! (`apparition_core::api` and `release`), and the companion Apparition on a device relies on
//! (the relay and an anisette server, `companion.rs`), kept running from the tray or menu bar.
//! Nothing here speaks a protocol of its own.
//!
//! Secrets: the Apple ID password and the .p12 password arrive from the page as command
//! arguments, are moved straight into the core (which drops them once used), and are never
//! logged, stored or echoed back. The pairing file stays in the shared device store and is
//! never sent to the page.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
// The app has no stdout or stderr (see applog.rs): a line printed there is lost. `cargo clippy` refuses it.
#![cfg_attr(not(test), deny(clippy::print_stderr, clippy::print_stdout))]

mod android;
mod applog;
mod companion;
mod developer;
mod flow;
mod host;
mod login_item;
mod report;
mod service;
mod store_process;
mod updater;
mod vm;
#[cfg(target_os = "macos")]
mod watchdog;
#[cfg(windows)]
mod webview2;

use std::sync::Arc;

use tauri::Manager;

fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .thread_name("tokio-rt-worker")
            // Windows defaults thread stacks to 1 MiB (vs 8 MiB on Unix); unoptimised debug
            // builds of the installer and signer exceed 1 MiB on worker/blocking threads.
            .thread_stack_size(8 << 20)
            .enable_all()
            .build()
            .expect("couldn't start async runtime")
    })
}

fn main() {
    // The Store's own process: no window, no tray, none of what follows.
    if let Some(code) = store_process::run_if_asked() {
        std::process::exit(code);
    }
    let runtime = runtime();
    tauri::async_runtime::set(runtime.handle().clone());

    apparition_core::api::init();
    // No WebView2, no window: said, with Microsoft's installer offered, rather than nothing at all.
    #[cfg(windows)]
    if !webview2::ensure(runtime) {
        return;
    }
    // Sign-in and install progress, kept across launches: `<data>/Apparition Installer/apparition-core.log`.
    apparition_core::init_logging(&apparition_core::api::DeviceStore::default().dir.join("apparition-core.log"), false);
    let state = Arc::new(flow::State::new());
    let companion_state = Arc::new(companion::CompanionState::new(&apparition_core::api::DeviceStore::default()));
    // The verbose record of sign-ins, if the person left it on (APPARITION_VERBOSE=1 already did it).
    if companion_state.verbose() {
        apparition_core::verbose::set(true);
    }
    let cleanup = state.clone();
    tauri::Builder::default()
        // Opening the app again shows the running one's window, which is also the way back to
        // it on a Linux desktop with no tray.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| companion::show_window(app)))
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, Some(vec![companion::HIDDEN])))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(state)
        .manage(companion_state.clone())
        .manage(service::BuildService::default())
        .manage(host::ServiceHost::default())
        .manage(updater::Updates::default())
        .invoke_handler(tauri::generate_handler![
            service::service_settings,
            host::host_status,
            host::host_connect,
            host::host_stop,
            host::host_set_at_login,
            host::host_replace_now,
            host::host_open_login_items,
            host::host_web_ui,
            host::host_settings,
            host::host_open_console,
            service::service_connect,
            service::service_disconnect,
            service::service_request,
            service::service_download,
            android::android_devices,
            android::android_connect,
            android::android_forget,
            android::android_info,
            android::android_apps,
            android::android_install,
            android::android_launch,
            android::android_stop,
            android::android_logs,
            android::android_screenshot,
            android::android_enable_wifi,
            android::android_reboot,
            flow::app_info,
            updater::check_update,
            updater::update_status,
            updater::install_update,
            companion::verbose_log,
            companion::set_verbose_log,
            companion::clear_verbose_log,
            companion::reveal_verbose_log,
            flow::open_downloads,
            flow::open_developer_link,
            flow::open_help,
            flow::open_ios16_report,
            report::open_issue,
            report::open_untested_report,
            flow::paired_devices,
            flow::discover,
            flow::forget_device,
            flow::pair_device,
            flow::usb_devices,
            flow::pair_usb_device,
            flow::answer_prompt,
            flow::cancel_prompt,
            flow::saved_settings,
            flow::set_mode,
            flow::xcode_version,
            flow::builtin_anisette,
            flow::android_anisette,
            flow::save_anisette_choice,
            flow::check_anisette_server,
            flow::apple_id_sign_in,
            flow::sign_out,
            flow::paired_mac,
            flow::pair_mac,
            flow::forget_paired_mac,
            flow::import_anisette_libraries,
            flow::anisette_unverified,
            flow::reset_anisette_libraries,
            flow::vm_setup_start,
            flow::vm_setup_stop,
            flow::pick_file,
            flow::import_certificate,
            flow::signing_key_from,
            flow::import_signing_key,
            flow::nearby_receive,
            companion::companion_allow_firewall,
            flow::nearby_stop,
            flow::nearby_browse,
            flow::nearby_send,
            flow::allow_new_certificate,
            flow::prepare_latest,
            flow::prepare_local,
            flow::install,
            flow::build_signing_summary,
            flow::hand_off_build_signing,
            flow::hand_off_pairing,
            flow::get_key_from_paired_mac,
            flow::find_macs,
            flow::send_developer_image,
            flow::list_certificates,
            flow::revoke_certificate,
            flow::list_app_ids,
            flow::delete_app_id,
            companion::companion_status,
            companion::auto_updates,
            companion::set_auto_updates,
            companion::companion_set_relay,
            companion::companion_set_anisette,
            companion::companion_set_advertise,
            companion::companion_pairing_decide,
            companion::key_request_decide,
            companion::companion_forget_device,
            companion::quit_app,
            companion::launch_at_login,
            companion::set_launch_at_login,
            vm::vm_status,
            vm::vm_setup,
            vm::vm_cancel,
            vm::vm_check,
            vm::vm_show,
            vm::vm_type_password,
            vm::vm_remove,
        ])
        .setup(move |app| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_title("Apparition");
            }
            // SIGTERM is a request to quit, like the menu's Quit: it goes through Tauri's exit so the
            // anisette VM is saved (RunEvent::Exit, below). Left alone, SIGTERM ends the process on the
            // spot, and the next start boots the VM from scratch instead of resuming it.
            #[cfg(unix)]
            {
                let handle = app.handle().clone();
                tauri::async_runtime::spawn(async move {
                    let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) else { return };
                    if term.recv().await.is_some() {
                        handle.exit(0);
                    }
                });
            }
            #[cfg(target_os = "macos")]
            {
                let handle = app.handle().clone();
                let state = app.state::<Arc<flow::State>>().inner().clone();
                let cleanup = move || {
                    vm::shutdown();
                    state.clean_up();
                    host::shutdown(&handle.state::<host::ServiceHost>());
                };
                watchdog::start(cleanup, companion::in_tray);
            }
            companion::setup(app.handle(), companion_state)?;
            updater::setup(app.handle());
            developer::setup(app.handle());
            vm::update_if_outdated(app.handle());
            // Started at login: straight to the tray.
            if std::env::args().any(|arg| arg == companion::HIDDEN) {
                companion::hide_window(app.handle());
            }
            Ok(())
        })
        // Closing the main window keeps the companion running; Quit is in the tray menu. Only the
        // main window: this handler sees every window, and the Store's Debug console ("console")
        // must close like any other, not be vetoed while it hides the main window instead.
        .on_window_event(|window, event| {
            if window.label() != "main" {
                return;
            }
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                companion::hide_window(window.app_handle());
            }
        })
        .build(tauri::generate_context!())
        .expect("couldn't start Apparition")
        .run(move |app, event| match event {
            tauri::RunEvent::Exit => {
                #[cfg(target_os = "macos")]
                watchdog::quitting();
                // The anisette VM is saved, so the next start resumes it rather than booting it.
                vm::shutdown();
                cleanup.clean_up();
                host::shutdown(&app.state::<host::ServiceHost>());
            }
            // macOS: opening the app again brings the window back when it was closed to the tray (see companion::reopen).
            #[cfg(target_os = "macos")]
            tauri::RunEvent::Reopen { has_visible_windows, .. } => companion::reopen(app, has_visible_windows),
            _ => {
                let _ = app;
            }
        });
}
