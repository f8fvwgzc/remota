//! The language the app speaks: the first supported one among the user's preferred languages.

use objc2_foundation::NSLocale;
use parking_lot::RwLock;

use crate::strings::{ENGLISH_ONLY, TABLES, Table};

static OVERRIDE: RwLock<Option<String>> = RwLock::new(None);

/// Forces a language, or goes back to the system's with `None`. Call [`crate::Hub::rerender`]
/// afterwards to update an open window.
pub fn set_override(code: Option<&str>) {
    *OVERRIDE.write() = code.map(str::to_owned);
}

/// Code of the language in use, such as `en` or `zh-Hans`.
pub fn resolved_code() -> String {
    if let Some(code) = &*OVERRIDE.read() {
        return code.clone();
    }
    let preferred = NSLocale::preferredLanguages();
    resolve(preferred.iter().map(|raw| raw.to_string())).to_owned()
}

fn resolve(preferred: impl IntoIterator<Item = String>) -> &'static str {
    preferred
        .into_iter()
        .find_map(|raw| match_supported(&raw))
        .unwrap_or("en")
}

fn match_supported(raw: &str) -> Option<&'static str> {
    let lower = raw.trim().to_lowercase().replace('_', "-");
    if lower.starts_with("zh") {
        let traditional = ["hant", "-tw", "-hk", "-mo"]
            .iter()
            .any(|tag| lower.contains(tag));
        return Some(if traditional { "zh-Hant" } else { "zh-Hans" });
    }
    let base = lower.split('-').find(|part| !part.is_empty())?;
    ["en", "ja", "ko", "de", "fr", "es", "pt"]
        .into_iter()
        .find(|code| *code == base)
}

fn lookup(table: Table, key: &str) -> Option<&'static str> {
    table
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, text)| *text)
}

fn table(code: &str) -> Option<Table> {
    TABLES
        .iter()
        .find(|(name, _)| *name == code)
        .map(|(_, table)| *table)
}

/// The text for `key` in the current language, with every `{name}` in `args` filled in.
///
/// Falls back to English, then to the key itself.
pub fn t(key: &str, args: &[(&str, &str)]) -> String {
    translate(&resolved_code(), key, args)
}

pub(crate) fn translate(code: &str, key: &str, args: &[(&str, &str)]) -> String {
    let text = table(code)
        .and_then(|table| lookup(table, key))
        .or_else(|| lookup(TABLES[0].1, key))
        .or_else(|| lookup(ENGLISH_ONLY, key))
        .unwrap_or(key);
    args.iter().fold(text.to_owned(), |text, (name, value)| {
        text.replace(&format!("{{{name}}}"), value)
    })
}

/// "just now", "5m ago" and so on, for two times in seconds since the Unix epoch.
pub(crate) fn relative_time(code: &str, then: f64, now: f64) -> String {
    let elapsed = (now - then).max(0.0) as i64;
    let ago = |key, unit: i64| translate(code, key, &[("n", &(elapsed / unit).to_string())]);
    match elapsed {
        ..60 => translate(code, "time.justNow", &[]),
        60..3600 => ago("time.minAgo", 60),
        3600..86400 => ago("time.hourAgo", 3600),
        _ => ago("time.dayAgo", 86400),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    fn placeholders(text: &str) -> BTreeSet<&str> {
        text.split('{')
            .skip(1)
            .filter_map(|rest| rest.split_once('}'))
            .map(|(name, _)| name)
            .collect()
    }

    fn keys(table: Table) -> BTreeSet<&'static str> {
        table.iter().map(|(key, _)| *key).collect()
    }

    #[test]
    fn every_language_has_every_key_with_the_same_placeholders() {
        let (first, english) = TABLES[0];
        assert_eq!((first, TABLES.len()), ("en", 9));
        for (code, table) in TABLES {
            assert_eq!(table.len(), english.len(), "{code} repeats or misses a key");
            assert_eq!(keys(table), keys(english), "{code}");
            for (key, text) in *table {
                assert!(
                    !text.trim().is_empty() && *text == text.trim(),
                    "{code} {key}"
                );
                let original = lookup(english, key).unwrap();
                assert_eq!(placeholders(text), placeholders(original), "{code} {key}");
                assert_eq!(
                    text.matches('{').count(),
                    text.matches('}').count(),
                    "{code} {key}"
                );
            }
        }
    }

    #[test]
    fn untranslated_errors_are_only_the_listed_ones() {
        assert_eq!(ENGLISH_ONLY.len(), 14);
        assert!(keys(ENGLISH_ONLY).is_disjoint(&keys(TABLES[0].1)));
        for (key, text) in ENGLISH_ONLY {
            assert_eq!(translate("ja", key, &[]), *text);
        }
    }

    /// Every key named in this crate's sources resolves, so a typo cannot reach the window.
    #[test]
    fn every_key_used_in_the_sources_exists() {
        let groups = keys(TABLES[0].1)
            .union(&keys(ENGLISH_ONLY))
            .copied()
            .collect::<BTreeSet<_>>();
        let prefixes = groups
            .iter()
            .map(|key| key.split('.').next().unwrap())
            .collect::<BTreeSet<_>>();
        let mut used = 0;
        for file in std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/src")).unwrap() {
            let source = std::fs::read_to_string(file.unwrap().path()).unwrap();
            for literal in source.split('"').skip(1).step_by(2) {
                let Some((prefix, rest)) = literal.split_once('.') else {
                    continue;
                };
                let is_key = prefixes.contains(prefix)
                    && !rest.is_empty()
                    && rest.chars().all(|c| c.is_ascii_alphabetic());
                if is_key && prefix != "network" {
                    assert!(groups.contains(literal), "{literal}");
                    used += 1;
                }
            }
        }
        assert!(used > 100);
    }

    #[test]
    fn the_original_brand_is_gone() {
        for (code, table) in TABLES.iter().copied().chain([("en-only", ENGLISH_ONLY)]) {
            for (key, text) in table {
                assert!(!text.to_lowercase().contains("tailremote"), "{code} {key}");
            }
        }
    }

    #[test]
    fn preferred_languages_resolve_to_supported_ones() {
        for (raw, code) in [
            ("en-GB", Some("en")),
            (" de_AT ", Some("de")),
            ("pt-BR", Some("pt")),
            ("zh", Some("zh-Hans")),
            ("zh-CN", Some("zh-Hans")),
            ("zh-Hans-HK", Some("zh-Hant")),
            ("zh_TW", Some("zh-Hant")),
            ("zh-Hant-CN", Some("zh-Hant")),
            ("zh-MO", Some("zh-Hant")),
            ("it-IT", None),
            ("", None),
            ("  ", None),
            ("-", None),
        ] {
            assert_eq!(match_supported(raw), code, "{raw:?}");
        }
        let list = |codes: &[&str]| codes.iter().map(|c| (*c).to_owned()).collect::<Vec<_>>();
        assert_eq!(resolve(list(&["it-IT", "fr-CA", "en"])), "fr");
        assert_eq!(resolve(list(&["it"])), "en");
        assert_eq!(resolve([]), "en");
    }

    #[test]
    fn arguments_fill_placeholders_and_unknown_keys_show_themselves() {
        assert_eq!(
            translate("de", "menu.connected", &[("count", "3")]),
            "Remota · 3 verbunden"
        );
        assert_eq!(
            translate(
                "fr",
                "update.downloading",
                &[("version", "2.0"), ("pct", "42")]
            ),
            "Téléchargement de v2.0… 42\u{a0}%"
        );
        assert_eq!(translate("xx", "menu.quit", &[]), "Quit Remota");
        assert_eq!(translate("en", "no.such.key", &[]), "no.such.key");
        assert_eq!(
            translate("en", "menu.connected", &[]),
            "Remota · {count} connected"
        );
    }

    #[test]
    fn relative_time_picks_the_largest_unit() {
        let ago = |seconds: f64| relative_time("en", 1_000_000.0 - seconds, 1_000_000.0);
        assert_eq!(ago(-30.0), "just now");
        assert_eq!(ago(59.9), "just now");
        assert_eq!(ago(60.0), "1m ago");
        assert_eq!(ago(3599.0), "59m ago");
        assert_eq!(ago(7200.0), "2h ago");
        assert_eq!(ago(86400.0 * 3.5), "3d ago");
    }
}
