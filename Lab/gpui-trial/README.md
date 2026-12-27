# GPUI Kit trial

The desktop app's Settings screen in GPUI Kit 1.1.0 (GPUI 0.3.0), with sample data, to judge whether
a native UI could replace the web view. Nothing here talks to a companion. Needs Rust 1.101
(`rust-toolchain.toml`); reads the app's `desktop/ui/strings.json`.

    cargo run --release -- [--lang ja|de|ru] [--height 1400] [--background]

The top bar shows the scale factor and window size in use. On X11, `GPUI_X11_SCALE_FACTOR=1.5`
overrides the scale.

## Checked 2026-12-27

| | Result |
| --- | --- |
| macOS 27 (1x display) | Renders; Japanese and German from system fonts |
| Windows 11, 100% | Renders, Japanese included |
| Linux Wayland (sway 1.10, software Vulkan) | 1x, 1.25x, 1.5x sharp; a 1 px dark strip at the right edge at 1.5x |
| Linux X11 (Xvfb, software Vulkan) | Follows `Xft.dpi` 144 as 1.5x |
| Release binary (stripped, LTO) | macOS arm64 14 MB, Windows x64 21 MB, Linux arm64 28 MB |
| Licences | 811 crates, no GPL; MPL-2.0 only in `cbindgen`, `dwrote`, `option-ext` |

Not checked: Windows at 125%/150% or across monitors, a VM without a GPU on Windows, clicking and
typing, Japanese input, screen readers, the tray menu and closing to the tray.

## Found

- `Radio` doesn't let its column shrink, so a long description runs out of its box; the width is
  capped by hand in `settings.rs`.
- GPUI 0.3.0 doesn't build with the Rust 1.97 the app uses.
