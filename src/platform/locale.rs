//! The languages and the region the desktop is set to.
//!
//! Windows keeps them in its own API and names them in the display language.
//! Linux keeps them in `LC_*` and `LANG`, which are POSIX tags such as
//! `de_AT.UTF-8`; Lily reads the tag, and names a YouTube content language or
//! region in English, as no translation catalogue for their names ships with
//! the app.

use std::sync::OnceLock;

/// The desktop's languages, most wanted first, NUL separated as Windows hands
/// them over: `LANGUAGE` is a colon list, and `LC_ALL`/`LC_MESSAGES`/`LANG`
/// name one.
pub fn ui_languages() -> &'static str {
    static LANGUAGES: OnceLock<String> = OnceLock::new();
    LANGUAGES.get_or_init(|| {
        let mut tags: Vec<String> = Vec::new();
        let mut push = |tag: &str| {
            let tag = normalise(tag);
            if !tag.is_empty() && !tags.iter().any(|seen| seen.eq_ignore_ascii_case(&tag)) {
                tags.push(tag);
            }
        };
        if let Ok(list) = std::env::var("LANGUAGE") {
            for tag in list.split(':') {
                push(tag);
            }
        }
        for name in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(tag) = std::env::var(name) {
                push(&tag);
            }
        }
        if tags.is_empty() {
            return String::new();
        }
        let mut joined = tags.join("\0");
        joined.push('\0');
        joined
    })
}

/// A POSIX locale name as a language tag: `de_AT.UTF-8` is `de-AT`, and
/// `C`/`POSIX` name nothing Lily can show.
fn normalise(tag: &str) -> String {
    // The codeset and any modifier come off first, so `C.UTF-8` is the `C`
    // locale and not a language called C.
    let tag = tag.trim().split(['.', '@']).next().unwrap_or_default();
    if tag.is_empty() || tag == "C" || tag == "POSIX" {
        return String::new();
    }
    let tag = tag.replace('_', "-");
    // `en-US` keeps its region; a bare language stays bare.
    tag
}

/// The country the desktop is set to, as Apple's storefront and `gl` want it:
/// two lowercase letters, or `None` when the locale names no country.
pub fn country() -> Option<String> {
    let tag = ui_languages().split('\0').next()?;
    // `de-AT` names one; `de` does not.
    let country = tag.split('-').nth(1)?;
    (country.len() == 2 && country.chars().all(|c| c.is_ascii_alphabetic()))
        .then(|| country.to_ascii_lowercase())
}

/// The English name of a YouTube content language, in the form Settings lists.
pub fn language_name(code: &str) -> String {
    let name = match code {
        "en" => "English",
        "de" => "German",
        "es-419" => "Spanish (Latin America)",
        "fr" => "French",
        "it" => "Italian",
        "ja" => "Japanese",
        "ko" => "Korean",
        "pt" => "Portuguese",
        "ru" => "Russian",
        "tr" => "Turkish",
        "zh-Hans" => "Chinese (Simplified)",
        "zh-Hant" => "Chinese (Traditional)",
        other => return other.to_owned(),
    };
    name.to_owned()
}

/// The English name of a content region, as ISO 3166-1 alpha-2 spells it.
pub fn region_name(code: &str) -> String {
    let name = match code {
        "AE" => "United Arab Emirates",
        "AR" => "Argentina",
        "AT" => "Austria",
        "AU" => "Australia",
        "BE" => "Belgium",
        "BO" => "Bolivia",
        "BR" => "Brazil",
        "CA" => "Canada",
        "CH" => "Switzerland",
        "CL" => "Chile",
        "CO" => "Colombia",
        "CR" => "Costa Rica",
        "CZ" => "Czechia",
        "DE" => "Germany",
        "DK" => "Denmark",
        "DO" => "Dominican Republic",
        "EC" => "Ecuador",
        "EE" => "Estonia",
        "EG" => "Egypt",
        "ES" => "Spain",
        "FI" => "Finland",
        "FR" => "France",
        "GB" => "United Kingdom",
        "GT" => "Guatemala",
        "HK" => "Hong Kong",
        "HN" => "Honduras",
        "HU" => "Hungary",
        "ID" => "Indonesia",
        "IE" => "Ireland",
        "IL" => "Israel",
        "IN" => "India",
        "IS" => "Iceland",
        "IT" => "Italy",
        "JP" => "Japan",
        "KE" => "Kenya",
        "KR" => "South Korea",
        "LU" => "Luxembourg",
        "MX" => "Mexico",
        "MY" => "Malaysia",
        "NG" => "Nigeria",
        "NI" => "Nicaragua",
        "NL" => "Netherlands",
        "NO" => "Norway",
        "NZ" => "New Zealand",
        "PA" => "Panama",
        "PE" => "Peru",
        "PH" => "Philippines",
        "PL" => "Poland",
        "PT" => "Portugal",
        "PY" => "Paraguay",
        "RO" => "Romania",
        "RS" => "Serbia",
        "RU" => "Russia",
        "SA" => "Saudi Arabia",
        "SE" => "Sweden",
        "SG" => "Singapore",
        "SV" => "El Salvador",
        "TH" => "Thailand",
        "TR" => "Türkiye",
        "TW" => "Taiwan",
        "TZ" => "Tanzania",
        "UA" => "Ukraine",
        "UG" => "Uganda",
        "US" => "United States",
        "UY" => "Uruguay",
        "VN" => "Vietnam",
        "ZA" => "South Africa",
        "ZW" => "Zimbabwe",
        other => return other.to_owned(),
    };
    name.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posix_locales_become_tags() {
        assert_eq!(normalise("de_AT.UTF-8"), "de-AT");
        assert_eq!(normalise("pt_BR@latin"), "pt-BR");
        assert_eq!(normalise("ja_JP.UTF-8"), "ja-JP");
        assert_eq!(normalise("C.UTF-8"), "");
        assert_eq!(normalise("POSIX"), "");
        assert_eq!(normalise("en_US"), "en-US");
    }

    #[test]
    fn names_languages_and_regions() {
        assert_eq!(language_name("ja"), "Japanese");
        assert_eq!(language_name("zh-Hans"), "Chinese (Simplified)");
        assert_eq!(language_name("xx"), "xx");
        assert_eq!(region_name("JP"), "Japan");
        assert_eq!(region_name("ZZ"), "ZZ");
    }
}
