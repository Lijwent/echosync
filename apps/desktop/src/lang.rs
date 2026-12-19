//! The app's texts, one catalogue per language in `ui/lang/`, used by the
//! window, the tray and the messages made here.
//!
//! To add a language: copy `en.json`, translate the values (keep the
//! `{placeholders}`), and add it to [`LANGUAGES`]. The tests check that
//! nothing is missing.

use std::collections::BTreeMap;
use std::fmt::Display;
use std::sync::{LazyLock, RwLock};

/// Language code and catalogue. The first one is the fallback.
const LANGUAGES: &[(&str, &str)] = &[
    ("en", include_str!("../ui/lang/en.json")),
    ("fr", include_str!("../ui/lang/fr.json")),
];

type Texts = BTreeMap<String, String>;

static CATALOGUES: LazyLock<Vec<(&str, Texts)>> = LazyLock::new(|| {
    LANGUAGES
        .iter()
        .map(|(code, json)| {
            (
                *code,
                serde_json::from_str(json).expect("a valid catalogue"),
            )
        })
        .collect()
});

/// Index of the language in use.
static CURRENT: RwLock<usize> = RwLock::new(0);

/// The language for a setting ("" follows the system): the first match of
/// "fr" with "fr-CA", else English.
fn pick(setting: &str, system: &[String]) -> usize {
    let base = |tag: &str| tag.split(['-', '_']).next().unwrap_or("").to_lowercase();
    let find = |tag: &str| LANGUAGES.iter().position(|(code, _)| *code == base(tag));
    if setting.is_empty() {
        system.iter().find_map(|tag| find(tag)).unwrap_or(0)
    } else {
        find(setting).unwrap_or(0)
    }
}

/// Uses this language from now on ("" follows the system).
pub fn choose(setting: &str) {
    let system: Vec<String> = sys_locale::get_locales().collect();
    *CURRENT.write().unwrap_or_else(|e| e.into_inner()) = pick(setting, &system);
}

fn current() -> &'static (&'static str, Texts) {
    &CATALOGUES[*CURRENT.read().unwrap_or_else(|e| e.into_inner())]
}

/// The text of `key`, with each `{name}` replaced by its value. Use [`tr!`].
pub fn text(key: &str, values: &[(&str, &dyn Display)]) -> String {
    let text = current()
        .1
        .get(key)
        .or_else(|| CATALOGUES[0].1.get(key))
        .map_or(key, String::as_str);
    // In one pass: a value may itself contain braces.
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once('{') {
        out.push_str(before);
        let (name, after) = after.split_once('}').unwrap_or((after, ""));
        if let Some((_, v)) = values.iter().find(|(n, _)| *n == name) {
            out.push_str(&v.to_string());
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// `tr!("send.title")`, `tr!("send.sending_to", name = receiver)`.
macro_rules! tr {
    ($key:literal $(, $name:ident = $value:expr)* $(,)?) => {
        $crate::lang::text($key, &[$((stringify!($name), &$value)),*])
    };
}
pub(crate) use tr;

/// What the window needs: the language in use, its texts, and the choices.
pub fn for_window() -> serde_json::Value {
    let (code, texts) = current();
    let languages: Vec<_> = CATALOGUES
        .iter()
        .map(|(code, t)| serde_json::json!({ "code": code, "name": t["language.name"] }))
        .collect();
    serde_json::json!({ "code": code, "texts": texts, "languages": languages })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn placeholders(text: &str) -> BTreeSet<&str> {
        text.split('{')
            .skip(1)
            .filter_map(|s| s.split_once('}').map(|(name, _)| name))
            .collect()
    }

    #[test]
    fn every_language_has_every_text() {
        let (_, english) = &CATALOGUES[0];
        for (code, texts) in CATALOGUES.iter() {
            for (key, text) in english {
                let t = texts.get(key).unwrap_or_else(|| panic!("{code}: no {key}"));
                assert!(!t.trim().is_empty(), "{code}: {key} is empty");
                assert_eq!(placeholders(t), placeholders(text), "{code}: {key}");
            }
            for key in texts.keys() {
                assert!(english.contains_key(key), "{code}: {key} is not used");
            }
        }
    }

    /// Every text asked for exists, and every text is asked for.
    #[test]
    fn texts_match_the_code() {
        let sources = [
            include_str!("../ui/index.html"),
            include_str!("../ui/app.js"),
            include_str!("main.rs"),
            include_str!("pairing.rs"),
            include_str!("receiving.rs"),
            include_str!("sending.rs"),
            include_str!("tray.rs"),
        ];
        let (_, english) = &CATALOGUES[0];
        let groups: BTreeSet<&str> = english
            .keys()
            .filter_map(|k| k.split_once('.').map(|(group, _)| group))
            .collect();
        let mut used = BTreeSet::new();
        for source in sources {
            for word in source.split(['"', '\'', '`', ',', ' ', '=']) {
                let is_key = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_';
                let Some((group, name)) = word.split_once('.') else {
                    continue;
                };
                if groups.contains(group) && !name.is_empty() && name.chars().all(is_key) {
                    if english.contains_key(word) {
                        used.insert(word);
                    } else {
                        // Only quoted ones: `state.paired` is code.
                        let quoted = ['"', '\'', '`']
                            .iter()
                            .any(|q| source.contains(&format!("{q}{word}{q}")));
                        assert!(!quoted, "no text {word:?}");
                    }
                }
            }
        }
        let unused: Vec<_> = english
            .keys()
            .filter(|k| !used.contains(k.as_str()) && *k != "language.name")
            .collect();
        assert!(unused.is_empty(), "not used: {unused:?}");
    }

    #[test]
    fn language_choice() {
        let fr = LANGUAGES.iter().position(|(c, _)| *c == "fr").unwrap();
        let system = |tags: &[&str]| tags.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(pick("", &system(&["fr-CA"])), fr);
        assert_eq!(pick("", &system(&["xx-YY", "fr_FR", "en-GB"])), fr);
        assert_eq!(pick("", &system(&["xx"])), 0);
        assert_eq!(pick("", &[]), 0);
        assert_eq!(pick("fr", &system(&["en-US"])), fr);
        assert_eq!(pick("en", &system(&["fr"])), 0);
    }

    const LIGHT: &str = "\n:root {";
    const DARK: &str = "\n:root[data-theme=\"dark\"] {";

    /// The colours in `ui/style.css`, by name.
    fn palette(start: &str) -> BTreeMap<&'static str, &'static str> {
        let css = include_str!("../ui/style.css");
        let (_, block) = css.split_once(start).expect("the palette");
        let (block, _) = block.split_once('}').unwrap();
        block
            .lines()
            .filter_map(|l| l.trim().strip_prefix("--")?.split_once(": "))
            .filter_map(|(name, v)| Some((name, v.split_once(';')?.0)))
            .collect()
    }

    /// The phone has the same colours.
    #[test]
    fn phone_has_the_same_colours() {
        let kotlin = include_str!("../../android/app/src/main/java/dev/echosync/android/Theme.kt");
        for (name, start) in [("Light", LIGHT), ("Dark", DARK)] {
            let (_, block) = kotlin
                .split_once(&format!("val {name} = Palette("))
                .unwrap();
            let (block, _) = block.split_once("\n)").unwrap();
            for (colour, hex) in palette(start) {
                // accent-text is accentText there.
                let mut words = colour.split('-');
                let mut camel = words.next().unwrap().to_string();
                for w in words {
                    camel.push_str(&w[..1].to_uppercase());
                    camel.push_str(&w[1..]);
                }
                let line = format!("{camel} = Color(0xFF{})", hex[1..].to_uppercase());
                assert!(block.contains(&line), "{name}: no {line}");
            }
        }
    }

    /// WCAG contrast of the colours used together in `ui/style.css`.
    #[test]
    fn colours_are_readable() {
        let luminance = |hex: &str| -> f64 {
            let channel = |i: usize| {
                let c = f64::from(u8::from_str_radix(&hex[i..i + 2], 16).unwrap()) / 255.0;
                if c <= 0.03928 {
                    c / 12.92
                } else {
                    ((c + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * channel(1) + 0.7152 * channel(3) + 0.0722 * channel(5)
        };
        let pairs = [
            ("text", "bg card field accent-soft", 4.5),
            ("muted", "bg card field accent-soft", 4.5),
            ("accent", "card accent-soft", 4.5),
            ("accent-text", "accent", 4.5),
            ("warn", "card warn-soft", 4.5),
            ("danger", "card", 4.5),
            ("edge", "card field", 3.0),
        ];
        for start in [LIGHT, DARK] {
            let colours = palette(start);
            for (front, backs, least) in pairs {
                for back in backs.split(' ') {
                    let (a, b) = (luminance(colours[front]), luminance(colours[back]));
                    let contrast = (a.max(b) + 0.05) / (a.min(b) + 0.05);
                    assert!(
                        contrast >= least,
                        "{start} {front} on {back}: {contrast:.2}"
                    );
                }
            }
        }
    }

    #[test]
    fn values_are_put_in_once() {
        assert_eq!(
            tr!("send.sending_to", name = "{name}"),
            "Sending to {name}."
        );
    }
}
