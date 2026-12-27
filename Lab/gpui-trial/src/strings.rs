//! The desktop app's own translated strings, so long German and Russian and Japanese text are real.

use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::Value;

pub const LANGUAGES: [&str; 4] = ["en", "de", "ja", "ru"];
static CURRENT: AtomicUsize = AtomicUsize::new(0);

pub fn current() -> usize {
    CURRENT.load(Ordering::Relaxed)
}

pub fn choose(index: usize) {
    CURRENT.store(index, Ordering::Relaxed);
}

/// The string for `key` in the chosen language, with `{placeholders}` filled from `values`.
pub fn t(key: &str, values: &[(&str, &str)]) -> String {
    static STRINGS: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    let strings = STRINGS.get_or_init(|| serde_json::from_str(include_str!("../../../desktop/ui/strings.json")).expect("strings.json"));
    let entry = &strings[key];
    let text = entry["translations"][LANGUAGES[current()]]["value"].as_str().or_else(|| entry["en"].as_str()).unwrap_or(key);
    values.iter().fold(text.to_string(), |text, (name, value)| text.replace(&format!("{{{name}}}"), value))
}
