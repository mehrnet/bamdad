//! UI locale resolution and Slint translation selection.
//!
//! The stored preference is either `system` (the default) or an explicit
//! bundled language code. In `system` mode the OS's ordered preferred-locale
//! list is matched against the bundled catalogs, with English as fallback.
//! Slint bundles the `.po` catalogs at build time and re-evaluates `@tr()`
//! bindings when the selected language changes.

use std::sync::RwLock;

use slint::ComponentHandle;

use crate::AppWindow;

pub(crate) const SYSTEM_LANGUAGE: &str = "system";
pub(crate) const DEFAULT_LANGUAGE: &str = "en";

static PREFERENCE: RwLock<String> = RwLock::new(String::new());
static APPLIED: RwLock<String> = RwLock::new(String::new());

/// Languages that have a bundled catalog, in settings-menu order.
pub(crate) fn available_languages() -> Vec<(String, String)> {
    let mut languages = vec![("en".to_string(), "English".to_string())];
    for code in env!("BAMDAD_TRANSLATION_LANGUAGES")
        .split(',')
        .map(str::trim)
        .filter(|code| !code.is_empty() && *code != "en")
    {
        languages.push((code.to_string(), native_name(code)));
    }
    languages
}

fn native_name(code: &str) -> String {
    match code {
        "en" => "English".to_string(),
        "fa" => "فارسی".to_string(),
        "ar" => "العربية".to_string(),
        "ru" => "Русский".to_string(),
        "de" => "Deutsch".to_string(),
        "fr" => "Français".to_string(),
        "es" => "Español".to_string(),
        "tr" => "Türkçe".to_string(),
        "zh" => "中文".to_string(),
        other => other.to_ascii_uppercase(),
    }
}

fn supported_codes() -> Vec<String> {
    available_languages()
        .into_iter()
        .map(|(code, _)| code)
        .collect()
}

/// Convert an arbitrary stored/imported value into a valid preference.
pub(crate) fn normalize_preference(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() || value.eq_ignore_ascii_case(SYSTEM_LANGUAGE) {
        return SYSTEM_LANGUAGE.to_string();
    }
    let supported = supported_codes();
    match language_match(value, &supported) {
        Some(code) => code,
        None => SYSTEM_LANGUAGE.to_string(),
    }
}

fn language_match(tag: &str, supported: &[String]) -> Option<String> {
    let normalized = tag.trim().replace('_', "-").to_ascii_lowercase();
    if normalized.is_empty() {
        return None;
    }
    if let Some(exact) = supported
        .iter()
        .find(|code| code.eq_ignore_ascii_case(&normalized))
    {
        return Some(exact.clone());
    }
    let base = normalized.split(['-', '@']).next().unwrap_or("");
    if base.is_empty() {
        return None;
    }
    supported
        .iter()
        .find(|code| code.eq_ignore_ascii_case(base))
        .cloned()
}

/// Resolve a stored preference against the OS's ordered preferred locales.
pub(crate) fn resolve_language(preference: &str, system_locales: &[String]) -> String {
    let preference = normalize_preference(preference);
    if preference != SYSTEM_LANGUAGE {
        return preference;
    }
    let supported = supported_codes();
    for tag in system_locales {
        if let Some(code) = language_match(tag, &supported) {
            return code;
        }
    }
    DEFAULT_LANGUAGE.to_string()
}

/// OS preferred locales, most preferred first.
pub(crate) fn system_locales() -> Vec<String> {
    #[cfg(target_os = "android")]
    {
        crate::android::preferred_locales()
    }
    #[cfg(not(target_os = "android"))]
    {
        sys_locale::get_locales().collect()
    }
}

/// Apply the stored preference to the Slint UI and return the resolved code.
pub(crate) fn apply_preference(ui: &AppWindow, preference: &str) -> String {
    let setting = normalize_preference(preference);
    // CI screenshot runs can force a language without touching the store.
    let effective = std::env::var("BAMDAD_PREVIEW_LOCALE")
        .ok()
        .map(|value| normalize_preference(&value))
        .unwrap_or_else(|| setting.clone());
    let selected = resolve_language(&effective, &system_locales());
    let changed = APPLIED
        .read()
        .map(|current| *current != selected)
        .unwrap_or(true);
    if changed {
        let _ = slint::select_bundled_translation(&selected);
        #[cfg(target_os = "android")]
        crate::android::set_native_locale(&selected);
        if let Ok(mut current) = APPLIED.write() {
            *current = selected.clone();
        }
    }
    if let Ok(mut current) = PREFERENCE.write() {
        *current = setting.clone();
    }
    if ui.get_language() != setting {
        ui.set_language(setting.into());
    }
    if changed {
        ui.window().request_redraw();
    }
    selected
}

pub(crate) fn preference_is_system() -> bool {
    PREFERENCE
        .read()
        .map(|preference| preference.as_str() == SYSTEM_LANGUAGE)
        .unwrap_or(true)
}

pub(crate) fn current_language() -> String {
    APPLIED
        .read()
        .map(|language| language.clone())
        .unwrap_or_else(|_| DEFAULT_LANGUAGE.to_string())
}

include!(concat!(env!("OUT_DIR"), "/rust_translations.rs"));

fn lookup(language: &str, source: &str) -> Option<&'static str> {
    RUST_TRANSLATIONS
        .iter()
        .find(|(code, _)| *code == language)
        .and_then(|(_, entries)| {
            entries
                .iter()
                .find(|(msgid, _)| *msgid == source)
                .map(|(_, translated)| *translated)
        })
}

/// Translate a Rust/controller user-facing string using the active catalog.
/// Unknown strings and logs deliberately fall back to English.
pub(crate) fn tr(source: &str) -> String {
    let language = current_language();
    lookup(&language, source)
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| source.to_string())
}

/// Translate a template and fill positional `{}` placeholders in order.
pub(crate) fn tr_fmt(source: &str, args: &[&str]) -> String {
    let mut text = tr(source);
    for arg in args {
        if let Some(index) = text.find("{}") {
            text.replace_range(index..index + 2, arg);
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_os_locale_with_base_language_and_english_fallback() {
        assert_eq!(
            resolve_language(SYSTEM_LANGUAGE, &["fa-IR".to_string()]),
            "fa"
        );
        assert_eq!(
            resolve_language(SYSTEM_LANGUAGE, &["de-DE".to_string(), "fa".to_string()]),
            "fa"
        );
        assert_eq!(
            resolve_language(SYSTEM_LANGUAGE, &["de-DE".to_string()]),
            DEFAULT_LANGUAGE
        );
        assert_eq!(resolve_language(SYSTEM_LANGUAGE, &[]), DEFAULT_LANGUAGE);
    }

    #[test]
    fn explicit_preference_overrides_os_locale() {
        assert_eq!(resolve_language("en", &["fa-IR".to_string()]), "en");
        assert_eq!(resolve_language("fa-IR", &["en-US".to_string()]), "fa");
        // An unsupported explicit value is sanitized to `system`, which then
        // resolves through the OS locale list.
        assert_eq!(resolve_language(" C ", &["fa".to_string()]), "fa");
    }

    #[test]
    fn rust_catalog_lookup_uses_active_language_and_falls_back_to_source() {
        assert_eq!(lookup("fa", "Disconnected"), Some("قطع اتصال"));
        assert_eq!(lookup("fa", "Reconnecting…"), Some("در حال اتصال مجدد…"));
        assert_eq!(lookup("fa", "not a catalog key"), None);
        assert_eq!(lookup("en", "Disconnected"), None);
    }

    #[test]
    fn normalizes_query_and_empty_preferences_to_system() {
        assert_eq!(normalize_preference(""), SYSTEM_LANGUAGE);
        assert_eq!(normalize_preference("SYSTEM"), SYSTEM_LANGUAGE);
        assert_eq!(normalize_preference("fa_IR"), "fa");
        assert_eq!(normalize_preference("xx-YY"), SYSTEM_LANGUAGE);
    }
}
