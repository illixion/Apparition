//! The tray or menu bar icon: open the window, quit.

use std::time::Duration;

use gpui_kit::App;
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

/// Adds the icon and watches its menu. Call once the app has launched, on the main thread.
pub fn install(cx: &mut App) -> Result<TrayIcon, Box<dyn std::error::Error>> {
    let menu = Menu::new();
    menu.append(&MenuItem::with_id("open", "Open Apparition Trial", true, None))?;
    menu.append(&MenuItem::with_id("quit", "Quit", true, None))?;
    // A plain ring, drawn here so the trial needs no image decoder.
    const SIDE: i32 = 32;
    let mut pixels = Vec::new();
    for y in 0..SIDE {
        for x in 0..SIDE {
            let d = (x - SIDE / 2).pow(2) + (y - SIDE / 2).pow(2);
            let on = (64..=196).contains(&d);
            let shade = if cfg!(target_os = "macos") { 0 } else { 200 };
            pixels.extend([shade, shade, shade, if on { 255 } else { 0 }]);
        }
    }
    let icon = Icon::from_rgba(pixels, SIDE as u32, SIDE as u32)?;
    let builder = TrayIconBuilder::new().with_menu(Box::new(menu)).with_tooltip("Apparition Trial");
    // A template icon takes the menu bar's own colour.
    #[cfg(target_os = "macos")]
    let builder = builder.with_icon_templated(icon);
    #[cfg(not(target_os = "macos"))]
    let builder = builder.with_icon(icon);
    let tray = builder.build()?;
    cx.spawn(async move |cx| {
        loop {
            cx.background_executor().timer(Duration::from_millis(100)).await;
            while let Ok(event) = MenuEvent::receiver().try_recv() {
                cx.update(|cx| match event.id.0.as_str() {
                    "open" => crate::show_window(cx),
                    "quit" => cx.quit(),
                    _ => {}
                });
            }
        }
    })
    .detach();
    Ok(tray)
}
