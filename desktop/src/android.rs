//! The Android device page's commands (see `apparition_core::android`).

use std::path::PathBuf;

use apparition_core::{android, api::DeviceStore};
use serde_json::{Value, json};
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;

use crate::flow::{Failure, blocking};

fn dir() -> PathBuf {
    DeviceStore::default().dir
}

async fn with<T: Send + 'static>(id: String, job: impl FnOnce(android::Android) -> Result<T, Failure> + Send + 'static) -> Result<T, Failure> {
    blocking(move || job(android::Android::open(&dir(), &id)?)).await
}

#[tauri::command]
pub async fn android_devices() -> Result<Value, Failure> {
    blocking(|| Ok(json!({ "devices": android::devices(&dir()), "hasAdb": android::has_adb() }))).await
}

#[tauri::command]
pub async fn android_connect(address: String) -> Result<android::Device, Failure> {
    blocking(move || Ok(android::connect(&dir(), &address)?)).await
}

#[tauri::command]
pub async fn android_forget(address: String) -> Result<(), Failure> {
    blocking(move || Ok(android::forget(&dir(), &address)?)).await
}

#[tauri::command]
pub async fn android_info(id: String) -> Result<android::Info, Failure> {
    with(id, |device| Ok(device.info()?)).await
}

#[tauri::command]
pub async fn android_apps(id: String) -> Result<Vec<android::App>, Failure> {
    with(id, |device| Ok(device.apps(false)?)).await
}

/// Installs `path` (a file dropped on the window), or one picked here. The file's name, or nothing
/// when the picker was cancelled.
#[tauri::command]
pub async fn android_install(app: AppHandle, id: String, path: Option<String>) -> Result<Option<String>, Failure> {
    blocking(move || {
        let path = match path {
            Some(path) => PathBuf::from(path),
            None => {
                let picked = app.dialog().file().set_title("Choose an APK").add_filter("Android apps", &["apk"]).blocking_pick_file();
                match picked.and_then(|p| p.into_path().ok()) {
                    Some(path) => path,
                    None => return Ok(None),
                }
            }
        };
        android::Android::open(&dir(), &id)?.install(&path)?;
        Ok(Some(path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()))
    })
    .await
}

#[tauri::command]
pub async fn android_launch(id: String, package: String) -> Result<(), Failure> {
    with(id, move |device| Ok(device.launch(&package)?)).await
}

#[tauri::command]
pub async fn android_stop(id: String, package: String) -> Result<(), Failure> {
    with(id, move |device| Ok(device.stop(&package)?)).await
}

#[tauri::command]
pub async fn android_logs(id: String, package: Option<String>) -> Result<String, Failure> {
    with(id, move |device| Ok(device.logs(package.as_deref(), 1000)?)).await
}

/// Saves a screenshot to Downloads and shows it there.
#[tauri::command]
pub async fn android_screenshot(app: AppHandle, id: String) -> Result<String, Failure> {
    let folder = app.path().download_dir().map_err(|e| Failure::new(e.to_string()))?;
    let path = with(id, move |device| {
        let png = device.screenshot()?;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let path = folder.join(format!("android-screenshot-{now}.png"));
        std::fs::write(&path, png)?;
        Ok(path)
    })
    .await?;
    let _ = app.opener().reveal_item_in_dir(&path);
    Ok(path.to_string_lossy().into_owned())
}

#[tauri::command]
pub async fn android_enable_wifi(id: String) -> Result<android::Device, Failure> {
    with(id, |device| Ok(device.enable_wifi(&dir())?)).await
}

#[tauri::command]
pub async fn android_reboot(id: String) -> Result<(), Failure> {
    with(id, |device| Ok(device.reboot()?)).await
}
