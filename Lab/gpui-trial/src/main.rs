//! A trial of GPUI Kit on the desktop app's Settings screen. Sample data only: nothing here talks
//! to a companion. Closing the window leaves the tray icon; the settings live on while it's closed.
//! `--background` (macOS) opens it without taking focus, for automated screenshots; `--lang ja`
//! starts in that language.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

extern crate gpui_kit as gpui;

mod settings;
mod strings;
mod tray;

use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::*;

use settings::{Model, Settings};

struct Shared {
    model: Entity<Model>,
    window: Option<AnyWindowHandle>,
}

impl Global for Shared {}

fn background() -> bool {
    std::env::args().any(|arg| arg == "--background")
}

/// `--height 1400` opens taller, to screenshot the whole screen.
fn height() -> f32 {
    std::env::args().skip_while(|arg| arg != "--height").nth(1).and_then(|h| h.parse().ok()).unwrap_or(720.)
}

/// Brings the window forward, opening a new one if it was closed to the tray.
fn show_window(cx: &mut App) {
    let shared = cx.global::<Shared>();
    let (model, window) = (shared.model.clone(), shared.window);
    if let Some(window) = window
        && window.update(cx, |_, window, _| window.activate_window()).is_ok()
    {
        cx.activate(true);
        return;
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::centered(None, size(px(820.), px(height())), cx)),
        window_min_size: Some(size(px(560.), px(420.))),
        titlebar: Some(TitlebarOptions { title: Some("Apparition Trial".into()), ..Default::default() }),
        focus: !background(),
        app_id: Some("com.illixion.apparition.gpui-trial".into()),
        ..Default::default()
    };
    let opened = gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| Settings::new(model, window, cx)));
    cx.spawn(async move |cx| {
        match opened.await {
            Ok((window, _)) => cx.update(|cx| cx.global_mut::<Shared>().window = Some(window)),
            Err(error) => eprintln!("couldn't open the window: {error}"),
        }
    })
    .detach();
    if !background() {
        cx.activate(true);
    }
}

fn main() {
    let mut args = std::env::args().skip_while(|arg| arg != "--lang").skip(1);
    if let Some(index) = args.next().and_then(|lang| strings::LANGUAGES.iter().position(|l| *l == lang)) {
        strings::choose(index);
    }
    let app = gpui_kit::application().with_assets(gpui_kit::assets::Assets);
    app.on_reopen(show_window);
    app.run(|cx| {
        gpui_kit::init(cx);
        #[cfg(target_os = "macos")]
        if background()
            && let Some(mtm) = objc2::MainThreadMarker::new()
        {
            objc2_app_kit::NSApplication::sharedApplication(mtm).setActivationPolicy(objc2_app_kit::NSApplicationActivationPolicy::Accessory);
        }
        Theme::change(if matches!(cx.window_appearance(), WindowAppearance::Dark | WindowAppearance::VibrantDark) { ThemeMode::Dark } else { ThemeMode::Light }, None, cx);
        cx.set_quit_mode(QuitMode::Explicit);
        let model = cx.new(|_| Model::default());
        cx.set_global(Shared { model, window: None });
        match tray::install(cx) {
            // Kept for as long as the app runs.
            Ok(icon) => std::mem::forget(icon),
            Err(error) => eprintln!("no tray icon: {error}"),
        }
        show_window(cx);
    });
}
