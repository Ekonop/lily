//! The language Lily shows, and Rust's own strings in it, from the catalogues
//! in `lang/` that Slint bundles for `@tr` too. Log messages stay English.

use std::{
    fmt::{Display, Write},
    sync::{
        OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
};

#[cfg(windows)]
use windows::Globalization::{GeographicRegion, Language};
#[cfg(windows)]
use windows_sys::Win32::Globalization::{GetUserPreferredUILanguages, MUI_LANGUAGE_NAME};

#[cfg(test)]
mod po;

struct LangStrings {
    blob: &'static str,
    offs: &'static [(u32, u16)],
}

struct LangPlurals {
    blob: &'static str,
    forms: &'static [(u32, u16)],
    index: &'static [(u16, u8)],
}

// `CODES`, each bundled language's folder in `lang/`, sorted; column-major
// string and plural blobs + `(offset, len)` span tables indexed by sorted key.
include!(concat!(env!("OUT_DIR"), "/strings.rs"));

/// Each language of `CODES` in its own name, for Settings.
pub const NAMES: [&str; CODES.len()] = [
    "Deutsch",
    "Español",
    "Français",
    "Italiano",
    "日本語",
    "한국어",
    "Português",
    "Русский",
    "Türkçe",
    "简体中文",
];

/// YouTube Music's 12 supported content languages.
pub const CONTENT_LANGUAGES: [&str; 12] = [
    "en", "de", "es-419", "fr", "it", "ja", "ko", "pt", "ru", "tr", "zh-Hans", "zh-Hant",
];

/// YouTube Music's 68 supported content regions (ISO 3166-1 alpha-2).
pub const CONTENT_REGIONS: [&str; 68] = [
    "AE", "AR", "AT", "AU", "BE", "BO", "BR", "CA", "CH", "CL", "CO", "CR", "CZ", "DE", "DK", "DO",
    "EC", "EE", "EG", "ES", "FI", "FR", "GB", "GT", "HK", "HN", "HU", "ID", "IE", "IL", "IN", "IS",
    "IT", "JP", "KE", "KR", "LU", "MX", "MY", "NG", "NI", "NL", "NO", "NZ", "PA", "PE", "PH", "PL",
    "PT", "PY", "RO", "RS", "RU", "SA", "SE", "SG", "SV", "TH", "TR", "TW", "TZ", "UA", "UG", "US",
    "UY", "VN", "ZA", "ZW",
];

pub fn is_valid_content_language(code: &str) -> bool {
    CONTENT_LANGUAGES.contains(&code)
}

pub fn is_valid_content_region(code: &str) -> bool {
    CONTENT_REGIONS.binary_search(&code).is_ok()
}

/// The active app language code, `"en"` for English.
pub fn code() -> &'static str {
    language().map_or("en", |i| CODES[i])
}

/// Language tags without repeats: the app's language, then Windows' display languages.
pub fn preferred_languages() -> Vec<String> {
    preferred_languages_from(code(), windows_languages())
}

fn preferred_languages_from(active: &str, windows: &str) -> Vec<String> {
    let mut tags: Vec<String> = Vec::new();
    for tag in std::iter::once(active).chain(windows.split('\0')) {
        let tag = tag.trim();
        if !tag.is_empty() && !tags.iter().any(|seen| seen.eq_ignore_ascii_case(tag)) {
            tags.push(tag.to_owned());
        }
    }
    tags
}

/// Active app language mapped to a YouTube `hl` code.
pub fn youtube_language() -> &'static str {
    youtube_language_for(code())
}

pub fn youtube_language_for(code: &str) -> &'static str {
    if code == "es" {
        return "es-419";
    }
    CONTENT_LANGUAGES
        .iter()
        .copied()
        .find(|&valid| valid == code)
        .unwrap_or("en")
}

/// Localised display name for a YouTube content language via Windows.
pub fn content_language_name(code: &str) -> String {
    static CACHE: [OnceLock<String>; CONTENT_LANGUAGES.len()] =
        [const { OnceLock::new() }; CONTENT_LANGUAGES.len()];
    let lookup = || language_name(code);
    match CONTENT_LANGUAGES.iter().position(|&c| c == code) {
        Some(i) => CACHE[i].get_or_init(lookup).clone(),
        None => lookup(),
    }
}

/// Localised display name for a YouTube content region via Windows.
pub fn content_region_name(code: &str) -> String {
    static CACHE: [OnceLock<String>; CONTENT_REGIONS.len()] =
        [const { OnceLock::new() }; CONTENT_REGIONS.len()];
    let lookup = || region_name(code);
    match CONTENT_REGIONS.binary_search(&code) {
        Ok(i) => CACHE[i].get_or_init(lookup).clone(),
        Err(_) => lookup(),
    }
}

/// What Windows calls a content language: its own name for it, in the
/// display language. Linux names it in English; see `platform::locale`.
#[cfg(windows)]
fn language_name(code: &str) -> String {
    let raw = Language::CreateLanguage(&windows::core::HSTRING::from(code))
        .and_then(|lang| lang.DisplayName())
        .map(|s| s.to_string_lossy())
        .unwrap_or_else(|_| code.to_owned());
    capitalise_first(&raw, display_name_language())
}

#[cfg(not(windows))]
fn language_name(code: &str) -> String {
    crate::platform::locale::language_name(code)
}

#[cfg(windows)]
fn region_name(code: &str) -> String {
    GeographicRegion::CreateGeographicRegion(&windows::core::HSTRING::from(code))
        .and_then(|region| region.DisplayName())
        .map(|s| s.to_string_lossy())
        .unwrap_or_else(|_| code.to_owned())
}

#[cfg(not(windows))]
fn region_name(code: &str) -> String {
    crate::platform::locale::region_name(code)
}

#[cfg(windows)]
fn display_name_language() -> &'static str {
    let win = windows_languages().split('\0').next().unwrap_or_default();
    if win.is_empty() { code() } else { win }
}

/// The primary language of a tag, as "de" of "de-AT" or "zh" of "zh_Hans".
pub fn base_language(code: &str) -> &str {
    let trimmed = code.trim();
    trimmed
        .split_once(['-', '_'])
        .map_or(trimmed, |(base, _)| base)
}

#[allow(dead_code)] // Windows' own capitalisation of a display name.
fn capitalise_first(text: &str, lang: &str) -> String {
    let mut chars = text.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let mut out = String::with_capacity(text.len());
    let base = base_language(lang);
    if first == 'i' && (base.eq_ignore_ascii_case("tr") || base.eq_ignore_ascii_case("az")) {
        out.push('İ');
    } else {
        out.extend(first.to_uppercase());
    }
    out.push_str(chars.as_str());
    out
}

/// 0 for English, else one more than the language's place in `CODES`.
static LANGUAGE: AtomicUsize = AtomicUsize::new(0);

fn language() -> Option<usize> {
    LANGUAGE.load(Ordering::Relaxed).checked_sub(1)
}

/// Picks the language: Settings' choice (a code of `CODES` or "en"), or with
/// none or one no longer bundled, the first of Windows' display languages
/// Lily has.
pub fn choose(setting: &str) {
    let index = match choice(setting) {
        0 => best(windows_languages()),
        chosen => chosen - 1,
    };
    LANGUAGE.store(index, Ordering::Relaxed);
}

/// Settings' Language entries: System, English, then each of `CODES` in
/// its own name.
pub fn choices() -> Vec<&'static str> {
    [tr!("System"), "English"]
        .into_iter()
        .chain(NAMES)
        .collect()
}

/// The entry of `choices` that `setting` is.
pub fn choice(setting: &str) -> usize {
    match setting {
        "en" => 1,
        code => CODES.iter().position(|c| *c == code).map_or(0, |i| i + 2),
    }
}

/// The setting for the entry of `choices` at `index`.
pub fn setting(index: usize) -> &'static str {
    match index {
        0 => "",
        1 => "en",
        i => CODES.get(i - 2).copied().unwrap_or_default(),
    }
}

/// Points Slint's `@tr` at the chosen language. Only once a window exists, as
/// Slint's bundle loads with the first one and picks from the region format.
pub fn apply_to_ui() {
    let code = language().map_or("en", |i| CODES[i]);
    if let Err(e) = slint::select_bundled_translation(code) {
        log::warn!("could not show the UI in {code}: {e}");
    }
}

/// The user's display languages in order, NUL-separated (cached once per process).
#[cfg(not(windows))]
fn windows_languages() -> &'static str {
    crate::platform::locale::ui_languages()
}

#[cfg(windows)]
fn windows_languages() -> &'static str {
    static LANGUAGES: OnceLock<String> = OnceLock::new();
    LANGUAGES.get_or_init(|| {
        let (mut count, mut len) = (0, 0);
        // SAFETY: with a null buffer it only writes the length needed to `len`.
        let asked = unsafe {
            GetUserPreferredUILanguages(
                MUI_LANGUAGE_NAME,
                &mut count,
                std::ptr::null_mut(),
                &mut len,
            )
        };
        if asked == 0 {
            return String::new();
        }
        let mut buffer = vec![0u16; len as usize];
        // SAFETY: `buffer` holds the `len` UTF-16 units it says it can take.
        let read = unsafe {
            GetUserPreferredUILanguages(
                MUI_LANGUAGE_NAME,
                &mut count,
                buffer.as_mut_ptr(),
                &mut len,
            )
        };
        if read == 0 {
            return String::new();
        }
        String::from_utf16_lossy(&buffer)
    })
}

/// The first of `preferred` (language tags, NUL-separated) that is English or
/// a language of `CODES`, as an index for `LANGUAGE`.
fn best(preferred: &str) -> usize {
    for tag in preferred.split('\0') {
        let tag = tag.to_ascii_lowercase();
        let base = base_language(&tag);
        if base == "en" {
            return 0;
        }
        // Only Simplified Chinese is bundled.
        if base == "zh" && ["hant", "tw", "hk", "mo"].iter().any(|t| tag.contains(t)) {
            continue;
        }
        let found = CODES.iter().position(|c| {
            c.split('-')
                .next()
                .unwrap_or_default()
                .eq_ignore_ascii_case(base)
        });
        if let Some(i) = found {
            return i + 1;
        }
    }
    0
}

/// Which plural form `n` takes, as the language's catalogue's `Plural-Forms`.
fn plural_form(code: &str, n: u64) -> usize {
    match code {
        "fr" | "pt" => usize::from(n > 1),
        "ja" | "ko" | "zh-Hans" => 0,
        "ru" if n % 10 == 1 && n % 100 != 11 => 0,
        "ru" if (2..=4).contains(&(n % 10)) && !(12..=14).contains(&(n % 100)) => 1,
        "ru" => 2,
        _ => usize::from(n != 1),
    }
}

/// `number`, as Rust writes it, with the chosen language's decimal mark, as
/// Slint writes its own.
pub fn decimal(number: String) -> String {
    decimal_in(language(), number)
}

fn decimal_in(lang: Option<usize>, number: String) -> String {
    match lang.map(|lang| CODES[lang]) {
        Some("de" | "es" | "fr" | "it" | "pt" | "ru" | "tr") => number.replace('.', ","),
        _ => number,
    }
}

fn blob_slice(blob: &'static str, (off, len): (u32, u16)) -> &'static str {
    let start = off as usize;
    &blob[start..start + len as usize]
}

fn key_index(keys: &[(u32, u16)], blob: &'static str, key: &str) -> Option<usize> {
    keys.binary_search_by(|&span| blob_slice(blob, span).cmp(key))
        .ok()
}

/// `id` in the chosen language, or as it is, as for an error that may be one
/// of `tr_noop!`'s.
pub fn text(id: &str) -> &str {
    text_in(language(), id)
}

fn text_in(lang: Option<usize>, id: &str) -> &str {
    lang.and_then(|lang| {
        let at = key_index(&STRING_KEYS, STRING_KEYS_BLOB, id)?;
        let table = &LANG_TABLES[lang];
        let span = table.offs[at];
        (span.1 > 0).then(|| blob_slice(table.blob, span))
    })
    .unwrap_or(id)
}

/// The form of `one`/`other` that `n` takes in the chosen language.
pub fn plural(one: &'static str, other: &'static str, n: u64) -> &'static str {
    plural_in(language(), one, other, n)
}

fn plural_in(lang: Option<usize>, one: &'static str, other: &'static str, n: u64) -> &'static str {
    lang.and_then(|lang| {
        let at = key_index(&PLURAL_KEYS, PLURAL_KEYS_BLOB, one)?;
        let table = &PLURAL_TABLES[lang];
        let (first, count) = table.index[at];
        let form = plural_form(CODES[lang], n);
        (form < count as usize).then(|| blob_slice(table.blob, table.forms[first as usize + form]))
    })
    .unwrap_or(if n == 1 { one } else { other })
}

/// `template` with each `{}` replaced by the next of `args`, `{0}` and on by
/// that one, and `{n}` by `count`, as Slint's `@tr` fills them.
pub fn fill(template: &str, count: Option<u64>, args: &[&dyn Display]) -> String {
    let mut out = String::with_capacity(template.len() + 32);
    let mut rest = template;
    let mut next = 0;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        rest = &rest[open..];
        let Some(close) = rest.find('}') else { break };
        let written = match &rest[1..close] {
            "" => {
                next += 1;
                args.get(next - 1).map(|a| write!(out, "{a}"))
            }
            "n" => count.map(|n| write!(out, "{n}")),
            place => (place.parse().ok())
                .and_then(|i: usize| args.get(i))
                .map(|a| write!(out, "{a}")),
        };
        if written.is_none() {
            out.push_str(&rest[..=close]);
        }
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    out
}

/// A catalogue string, filled as `fill` does when given arguments.
macro_rules! tr {
    ($id:literal) => {
        $crate::i18n::text($id)
    };
    ($id:literal, $($arg:expr),+ $(,)?) => {
        $crate::i18n::fill($crate::i18n::text($id), None, &[$(&$arg as &dyn std::fmt::Display),+])
    };
}

/// A catalogue string with plural forms, chosen by `n` and filled with it as
/// `{n}`, and with any further arguments.
macro_rules! trn {
    ($one:literal, $other:literal, $n:expr $(, $arg:expr)* $(,)?) => {{
        let n: u64 = $n;
        $crate::i18n::fill(
            $crate::i18n::plural($one, $other, n),
            Some(n),
            &[$(&$arg as &dyn std::fmt::Display),*],
        )
    }};
}

/// A catalogue string kept in English where it is declared, as in a `const`,
/// and put through `text` where it is shown.
macro_rules! tr_noop {
    ($id:literal) => {
        $id
    };
}

pub(crate) use {tr, tr_noop, trn};

pub fn month(month: time::Month) -> &'static str {
    use time::Month::*;
    match month {
        January => tr!("January"),
        February => tr!("February"),
        March => tr!("March"),
        April => tr!("April"),
        May => tr!("May"),
        June => tr!("June"),
        July => tr!("July"),
        August => tr!("August"),
        September => tr!("September"),
        October => tr!("October"),
        November => tr!("November"),
        December => tr!("December"),
    }
}

pub fn weekday(weekday: time::Weekday) -> &'static str {
    use time::Weekday::*;
    match weekday {
        Monday => tr!("Monday"),
        Tuesday => tr!("Tuesday"),
        Wednesday => tr!("Wednesday"),
        Thursday => tr!("Thursday"),
        Friday => tr!("Friday"),
        Saturday => tr!("Saturday"),
        Sunday => tr!("Sunday"),
    }
}

/// "4 December", each month its own template, so a language orders the day
/// and gives the month the case a date takes.
pub fn day_month(date: time::Date) -> String {
    use time::Month::*;
    let day = date.day();
    match date.month() {
        January => tr!("{} January", day),
        February => tr!("{} February", day),
        March => tr!("{} March", day),
        April => tr!("{} April", day),
        May => tr!("{} May", day),
        June => tr!("{} June", day),
        July => tr!("{} July", day),
        August => tr!("{} August", day),
        September => tr!("{} September", day),
        October => tr!("{} October", day),
        November => tr!("{} November", day),
        December => tr!("{} December", day),
    }
}

/// "4 December 2025", ordered and joined as the chosen language writes dates.
pub fn day_month_year(day_month: &str, year: i32) -> String {
    day_month_year_in(code(), day_month, year)
}

fn day_month_year_in(lang: &str, day_month: &str, year: i32) -> String {
    match lang {
        "ja" | "zh-Hans" => format!("{year}年{day_month}"),
        "ko" => format!("{year}년 {day_month}"),
        "es" | "pt" => format!("{day_month} de {year}"),
        _ => format!("{day_month} {year}"),
    }
}

/// "Tuesday 4 December", as Home heads it.
pub fn weekday_date(date: time::Date) -> String {
    use time::Weekday::*;
    let day = day_month(date);
    match date.weekday() {
        Monday => tr!("Monday {}", day),
        Tuesday => tr!("Tuesday {}", day),
        Wednesday => tr!("Wednesday {}", day),
        Thursday => tr!("Thursday {}", day),
        Friday => tr!("Friday {}", day),
        Saturday => tr!("Saturday {}", day),
        Sunday => tr!("Sunday {}", day),
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, fs, path::Path};

    use super::*;

    /// Each language's `Plural-Forms`, as `plural_form` follows them.
    const PLURAL_FORMS: [(&str, &str); 10] = [
        ("de", "nplurals=2; plural=(n != 1);"),
        ("es", "nplurals=2; plural=(n != 1);"),
        ("fr", "nplurals=2; plural=(n > 1);"),
        ("it", "nplurals=2; plural=(n != 1);"),
        ("ja", "nplurals=1; plural=0;"),
        ("ko", "nplurals=1; plural=0;"),
        ("pt", "nplurals=2; plural=(n > 1);"),
        (
            "ru",
            "nplurals=3; plural=(n%10==1 && n%100!=11 ? 0 : n%10>=2 && n%10<=4 && (n%100<10 || n%100>=20) ? 1 : 2);",
        ),
        ("tr", "nplurals=2; plural=(n != 1);"),
        ("zh-Hans", "nplurals=1; plural=0;"),
    ];

    fn read(path: &Path) -> Vec<po::Entry> {
        let text = fs::read_to_string(path).unwrap_or_else(|e| panic!("{path:?}: {e}"));
        po::parse(&text).unwrap_or_else(|e| panic!("{path:?}: {e}"))
    }

    fn lang() -> &'static Path {
        Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/lang"))
    }

    /// The arguments a string takes, `{}` counted in turn as `fill` does.
    fn placeholders(text: &str) -> Vec<String> {
        let mut found = Vec::new();
        let mut next = 0;
        let mut rest = text;
        while let Some(open) = rest.find('{') {
            let Some(close) = rest[open..].find('}') else {
                break;
            };
            match &rest[open + 1..open + close] {
                "" => {
                    found.push(next.to_string());
                    next += 1;
                }
                name => found.push(name.to_owned()),
            }
            rest = &rest[open + close + 1..];
        }
        found.sort();
        found
    }

    #[test]
    fn catalogues_read_and_keep_placeholders() {
        let template = read(&lang().join("lily.pot"));
        let ids: HashSet<_> = template.iter().map(|e| (&e.context, &e.id)).collect();
        assert_eq!(ids.len(), template.len(), "an id is listed twice");
        let mut codes: Vec<_> = (fs::read_dir(lang()).unwrap().filter_map(Result::ok))
            .filter(|e| e.path().is_dir())
            .map(|e| e.file_name().into_string().unwrap())
            .collect();
        codes.sort();
        assert_eq!(codes, CODES);
        assert_eq!(PLURAL_FORMS.map(|(code, _)| code), CODES);
        for (code, forms) in PLURAL_FORMS {
            let entries = read(&lang().join(code).join("LC_MESSAGES/lily.po"));
            let header = &entries
                .iter()
                .find(|e| e.id.is_empty())
                .expect("a header")
                .strs[0];
            assert!(
                header.contains(&format!("Plural-Forms: {forms}\n")),
                "{code}'s header"
            );
            let count: usize = forms[9..10].parse().unwrap();
            let listed: HashSet<_> = entries.iter().map(|e| (&e.context, &e.id)).collect();
            let differ: Vec<_> = ids.symmetric_difference(&listed).take(5).collect();
            assert!(
                differ.is_empty(),
                "{code} differs from the template: {differ:?}"
            );
            for entry in entries.iter().filter(|e| !e.id.is_empty()) {
                let id = &entry.id;
                match &entry.plural {
                    None => assert_eq!(entry.strs.len(), 1, "{code}: {id}"),
                    Some(_) => assert_eq!(entry.strs.len(), count, "{code}: {id}'s forms"),
                }
                // Rust's tables skip one partly filled, where Slint may not.
                assert!(
                    entry.translated() || entry.strs.iter().all(String::is_empty),
                    "{code}: {id} is partly translated or fuzzy"
                );
                for text in entry.strs.iter().filter(|s| !s.is_empty()) {
                    // Every form takes the count; the other arguments are the plural's.
                    let english = entry.plural.as_ref().unwrap_or(id);
                    let mut wanted = placeholders(english);
                    let mut got = placeholders(text);
                    if entry.plural.is_some() {
                        wanted.retain(|p| p != "n");
                        got.retain(|p| p != "n");
                    }
                    assert_eq!(got, wanted, "{code}: {text:?} for {id:?}");
                }
            }
        }
    }

    /// A string as lily.pot keys it: context, id and plural.
    type Key = (Option<String>, String, Option<String>);

    /// Each call of one of `markers` in `text`: its key, Rust's or Slint's
    /// escapes undone, a context before `=>` and a plural after `|`, and the
    /// text after them.
    fn calls<'a>(text: &'a str, markers: &[&str]) -> Vec<(Key, &'a str)> {
        fn literal(text: &str) -> Option<(String, &str)> {
            let mut out = String::new();
            let mut chars = text.strip_prefix('"')?.char_indices();
            while let Some((at, c)) = chars.next() {
                match c {
                    '"' => return Some((out, &text[at + 2..])),
                    '\\' => match chars.next()?.1 {
                        'u' => {
                            let hex: String = chars
                                .by_ref()
                                .map(|(_, c)| c)
                                .skip(1)
                                .take_while(|&c| c != '}')
                                .collect();
                            out.push(char::from_u32(u32::from_str_radix(&hex, 16).ok()?)?);
                        }
                        'n' => out.push('\n'),
                        c => out.push(c),
                    },
                    c => out.push(c),
                }
            }
            None
        }
        let mut found = Vec::new();
        for marker in markers {
            for (at, _) in text.match_indices(marker) {
                // Not a marker quoted, as this test's own are, nor the end
                // of another name, as `include_str!(`.
                let before = text[..at].chars().next_back();
                if before.is_some_and(|c| c == '"' || c == '_' || c.is_alphanumeric()) {
                    continue;
                }
                let mut rest = text[at + marker.len()..].trim_start();
                let (mut context, mut id, mut plural) = (None, None, None);
                while let Some((value, after)) = literal(rest) {
                    rest = after.trim_start();
                    let slot = if id.is_some() {
                        &mut plural
                    } else if rest.starts_with("=>") {
                        &mut context
                    } else {
                        &mut id
                    };
                    *slot = Some(value);
                    rest = match rest.strip_prefix("=>").or_else(|| rest.strip_prefix('|')) {
                        Some(next) => next.trim_start(),
                        // `trn!`'s plural follows a comma.
                        None if *marker == "trn!(" => match rest.strip_prefix(',') {
                            Some(next) if next.trim_start().starts_with('"') => next.trim_start(),
                            _ => break,
                        },
                        None => break,
                    };
                }
                if let Some(id) = id {
                    found.push(((context, id, plural), rest));
                }
            }
        }
        found
    }

    /// How many arguments follow a call's literals: its top-level commas up
    /// to the bracket closing it, a trailing one aside.
    fn arguments(rest: &str) -> usize {
        let (mut depth, mut commas, mut filled) = (0, 0, false);
        let (mut quoted, mut escaped) = (false, false);
        for c in rest.chars() {
            if quoted {
                match c {
                    _ if escaped => escaped = false,
                    '\\' => escaped = true,
                    '"' => quoted = false,
                    _ => {}
                }
                continue;
            }
            match c {
                '"' => quoted = true,
                '(' | '[' | '{' => depth += 1,
                ')' | ']' | '}' if depth == 0 => break,
                ')' | ']' | '}' => depth -= 1,
                ',' if depth == 0 => {
                    commas += 1;
                    filled = false;
                    continue;
                }
                _ => {}
            }
            filled |= !c.is_whitespace();
        }
        commas - usize::from(commas > 0 && !filled)
    }

    fn sources(dir: &Path, extension: &str, into: &mut Vec<String>) {
        for entry in fs::read_dir(dir).unwrap().filter_map(Result::ok) {
            let path = entry.path();
            if path.is_dir() {
                sources(&path, extension, into);
            } else if path.extension().is_some_and(|e| e == extension) {
                into.push(fs::read_to_string(&path).unwrap());
            }
        }
    }

    #[test]
    fn template_lists_every_string() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let template = read(&lang().join("lily.pot"));
        let listed: HashSet<Key> = (template.iter())
            .filter(|e| !e.id.is_empty())
            .map(|e| (e.context.clone(), e.id.clone(), e.plural.clone()))
            .collect();
        let (mut ui, mut rust) = (Vec::new(), Vec::new());
        sources(&root.join("ui"), "slint", &mut ui);
        sources(&root.join("src"), "rs", &mut rust);
        let used: HashSet<Key> = (ui.iter().flat_map(|t| calls(t, &["@tr("])))
            .chain(
                rust.iter()
                    .flat_map(|t| calls(t, &["tr!(", "trn!(", "tr_noop!("])),
            )
            .map(|(key, _)| key)
            .collect();
        let missing: Vec<_> = used.difference(&listed).collect();
        assert!(missing.is_empty(), "not in lily.pot: {missing:?}");
        let unused: Vec<_> = listed.difference(&used).collect();
        assert!(
            unused.is_empty(),
            "lily.pot lists unused strings: {unused:?}"
        );
    }

    /// Rust's strings are in its tables only where lily.pot names a `src/`
    /// file, which is kept by hand, and `fill` leaves a missing argument as is.
    #[test]
    fn rust_strings_are_bundled_with_their_arguments() {
        let mut rust = Vec::new();
        sources(&lang().with_file_name("src"), "rs", &mut rust);
        let taken = |text: &str| {
            let mut found = placeholders(text);
            found.dedup();
            found.retain(|p| p != "n");
            found.len()
        };
        for text in &rust {
            for ((_, id, _), rest) in calls(text, &["tr!(", "tr_noop!("]) {
                let id = id.as_str();
                let bundled = key_index(&STRING_KEYS, STRING_KEYS_BLOB, id).is_some();
                assert!(bundled, "{id:?} is not bundled");
                // None where the template is filled later.
                let given = arguments(rest);
                assert!(given == 0 || given == taken(id), "{id:?} takes {given}");
            }
            for ((_, one, other), rest) in calls(text, &["trn!("]) {
                let one = one.as_str();
                let bundled = key_index(&PLURAL_KEYS, PLURAL_KEYS_BLOB, one).is_some();
                assert!(bundled, "{one:?} is not bundled");
                let other = other.unwrap_or_else(|| panic!("{one:?} has no plural"));
                assert_eq!(arguments(rest), 1 + taken(&other), "{one:?}'s arguments");
            }
        }
    }

    #[test]
    fn picks_the_first_language_lily_has() {
        let index = |code| CODES.iter().position(|c| *c == code).unwrap() + 1;
        assert_eq!(best("de-DE\0en-US\0"), index("de"));
        assert_eq!(best("en-GB\0de-DE"), 0);
        assert_eq!(best("nl-NL\0fr-CA"), index("fr"));
        assert_eq!(best("zh-TW\0ja-JP"), index("ja"));
        assert_eq!(best("zh-Hans-CN"), index("zh-Hans"));
        assert_eq!(best("zh-CN"), index("zh-Hans"));
        assert_eq!(best("pt-PT"), index("pt"));
        assert_eq!(best(""), 0);
        assert_eq!(best("nl-NL"), 0);
    }

    #[test]
    fn preferred_languages_puts_active_first_and_deduplicates() {
        assert_eq!(
            preferred_languages_from("de", "en-GB\0de\0DE\0fr-FR\0\0"),
            vec!["de", "en-GB", "fr-FR"]
        );
        assert_eq!(
            preferred_languages_from("zh-Hans", "zh-hans\0zh-Hans-CN\0\0"),
            vec!["zh-Hans", "zh-Hans-CN"]
        );
        assert_eq!(preferred_languages_from("en", ""), vec!["en"]);
        assert_eq!(preferred_languages_from("en", "\0 \0\0"), vec!["en"]);
        assert_eq!(preferred_languages_from("", "ja-JP\0\0"), vec!["ja-JP"]);

        let live = preferred_languages();
        assert!(!live.is_empty());
        assert_eq!(live[0], code());
        assert!(live.iter().all(|tag| !tag.is_empty()));
        for (i, tag) in live.iter().enumerate() {
            assert!(
                !live[..i].iter().any(|prev| prev.eq_ignore_ascii_case(tag)),
                "duplicate language tag: {tag}"
            );
        }
    }

    #[test]
    fn settings_choices_round_trip() {
        assert_eq!(choices().len(), CODES.len() + 2);
        for i in 0..choices().len() {
            assert_eq!(choice(setting(i)), i);
        }
        assert_eq!(
            choice("xx"),
            0,
            "a language no longer bundled follows Windows"
        );
    }

    #[test]
    fn fills_in_turn_by_place_and_the_count() {
        assert_eq!(fill("{} and {}", None, &[&1, &"two"]), "1 and two");
        assert_eq!(fill("{1} before {0}", None, &[&"a", &"b"]), "b before a");
        assert_eq!(fill("{n} of {}", Some(3), &[&"x"]), "3 of x");
        assert_eq!(fill("{} {}", None, &[&1]), "1 {}", "a missing one stays");
        assert_eq!(fill("100%", None, &[]), "100%");
    }

    #[test]
    fn decimal_mark_follows_the_language() {
        let index = |code| CODES.iter().position(|c| *c == code);
        assert_eq!(decimal_in(None, "1.5".into()), "1.5");
        assert_eq!(decimal_in(index("de"), "1.5".into()), "1,5");
        assert_eq!(decimal_in(index("ja"), "1.5".into()), "1.5");
    }

    #[test]
    fn words_dates() {
        let date = time::Date::from_calendar_date(2026, time::Month::December, 1).unwrap();
        assert_eq!(day_month(date), "1 December");
        assert_eq!(day_month_year("1 December", 2026), "1 December 2026");
        assert_eq!(day_month_year_in("ja", "12月1日", 2026), "2026年12月1日");
        assert_eq!(
            day_month_year_in("zh-Hans", "12月1日", 2026),
            "2026年12月1日"
        );
        assert_eq!(day_month_year_in("ko", "12월 1일", 2026), "2026년 12월 1일");
        assert_eq!(
            day_month_year_in("es", "1 de diciembre", 2026),
            "1 de diciembre de 2026"
        );
        assert_eq!(
            day_month_year_in("pt", "1 de dezembro", 2026),
            "1 de dezembro de 2026"
        );
        assert_eq!(
            day_month_year_in("de", "1. Dezember", 2026),
            "1. Dezember 2026"
        );
        assert_eq!(weekday_date(date), "Tuesday 1 December");
    }

    #[test]
    fn content_region_binary_search_and_display_names() {
        assert!(CONTENT_REGIONS.windows(2).all(|w| w[0] < w[1]));
        for code in CONTENT_REGIONS {
            assert!(is_valid_content_region(code), "{code}");
        }
        for invalid in ["", "AA", "XX", "ZZ", "us", "jp"] {
            assert!(!is_valid_content_region(invalid), "{invalid}");
        }
        assert_eq!(content_language_name("ja"), content_language_name("ja"));
        assert!(!content_language_name("ja").is_empty());
        assert_eq!(content_region_name("JP"), content_region_name("JP"));
        assert!(!content_region_name("JP").is_empty());
    }

    #[test]
    fn capitalises_turkish_and_azerbaijani_dotted_i() {
        assert_eq!(capitalise_first("ingilizce", "tr"), "İngilizce");
        assert_eq!(capitalise_first("ingilizce", "tr-TR"), "İngilizce");
        assert_eq!(capitalise_first("ingilis", "az"), "İngilis");
        assert_eq!(capitalise_first("ingilis", "az-Latn-AZ"), "İngilis");
        assert_eq!(capitalise_first("ıspanak", "tr"), "Ispanak");
        assert_eq!(capitalise_first("italien", "fr"), "Italien");
        assert_eq!(capitalise_first("italiano", "es-ES"), "Italiano");
        assert_eq!(capitalise_first("", "tr"), "");
        assert_eq!(capitalise_first("日本語", "ja"), "日本語");
    }

    #[test]
    fn plural_forms_follow_each_language() {
        let forms = |code| [0, 1, 2, 5, 11, 21, 22, 112].map(|n| plural_form(code, n));
        assert_eq!(forms("de"), [1, 0, 1, 1, 1, 1, 1, 1]);
        assert_eq!(forms("fr"), [0, 0, 1, 1, 1, 1, 1, 1]);
        assert_eq!(forms("ja"), [0; 8]);
        assert_eq!(forms("ru"), [2, 0, 1, 2, 2, 0, 1, 2]);
    }

    #[test]
    fn looks_up_each_language_and_falls_back_to_english() {
        for (at, &span) in STRING_KEYS.iter().enumerate() {
            let id = blob_slice(STRING_KEYS_BLOB, span);
            assert_eq!(text_in(None, id), id);
            for (lang, table) in LANG_TABLES.iter().enumerate() {
                let s = blob_slice(table.blob, table.offs[at]);
                assert_eq!(text_in(Some(lang), id), if s.is_empty() { id } else { s });
            }
        }
        for (at, &span) in PLURAL_KEYS.iter().enumerate() {
            let one = blob_slice(PLURAL_KEYS_BLOB, span);
            assert_eq!(plural_in(None, one, "other", 1), one);
            assert_eq!(plural_in(None, one, "other", 2), "other");
            for (lang, table) in PLURAL_TABLES.iter().enumerate() {
                let got = plural_in(Some(lang), one, "other", 5);
                let form = plural_form(CODES[lang], 5);
                let (first, count) = table.index[at];
                let expected = if form < count as usize {
                    blob_slice(table.blob, table.forms[first as usize + form])
                } else {
                    "other"
                };
                assert_eq!(got, expected);
            }
        }
        assert_eq!(
            text_in(Some(0), "not a catalogue string"),
            "not a catalogue string"
        );
    }
}
