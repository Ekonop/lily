//! Lyrics translated into Windows' language by Better Lyrics, then Google, which also romanises
//! scripts the PC can't; kept on disk per song, source and language once whole.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha1::{Digest, Sha1};
#[cfg(windows)]
use windows_sys::Win32::Globalization::{GetUserDefaultUILanguage, LCIDToLocaleName};

use super::is_break;
use crate::{http, lru::LruCache, platform::romanise, settings};

const UNISON: &str = "https://unison.betterlyrics.org/translate";
const GOOGLE: &str = "https://translate.googleapis.com/translate_a/single";
/// Google's other keyless client, for when the first is busy.
const GOOGLE_BUSY: &str = "https://clients5.google.com/translate_a/t";
/// Far past a song's translation.
const MAX_BODY: usize = 1 << 20;
/// Lines per request to Google, by characters, so none is refused as too long.
const BATCH_CHARS: usize = 4000;
/// Past this, those read longest ago go: some thousand songs.
const BUDGET: u64 = 5_000_000;
const RAM_CACHE_LIMIT: usize = 16;
const PRUNE_EVERY: u64 = 20;

static WRITES: AtomicU64 = AtomicU64::new(0);

fn ram_cache() -> &'static Mutex<LruCache<String, Translated>> {
    static CACHE: OnceLock<Mutex<LruCache<String, Translated>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(LruCache::new(RAM_CACHE_LIMIT)))
}

fn ram_get(key: &str) -> Option<Translated> {
    let mut cache = ram_cache().lock().unwrap_or_else(PoisonError::into_inner);
    cache.get(key).cloned()
}

fn ram_put(key: String, found: &Translated) {
    if found.lines.is_empty() {
        return;
    }
    let mut cache = ram_cache().lock().unwrap_or_else(PoisonError::into_inner);
    cache.set(key, found.clone());
}

/// Each distinct sung line's translation, `""` where it needs none, and its
/// romanisation where a service gave one.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Translated {
    pub lines: HashMap<String, String>,
    pub romanised: HashMap<String, String>,
}

impl Translated {
    /// Kept unless it only repeats the line.
    fn take(&mut self, line: &str, translation: &str) {
        let translation = translation.trim();
        let kept = if translation == line.trim() {
            ""
        } else {
            translation
        };
        self.lines.insert(line.to_owned(), kept.to_owned());
    }
}

/// `lines`' translations, kept by language and the exact set of distinct trimmed lines;
/// a partial hit on that set asks only for the lines still missing.
pub async fn translate(lines: &[String], want_romanise: bool) -> Translated {
    let asked = asked(lines);
    if asked.is_empty() {
        return Translated::default();
    }
    let target = target();
    let key = cache_key(target, &asked);
    let path = kept_path(&key);
    let (mut found, from_ram) = match ram_get(&key) {
        Some(hit) => (hit, true),
        None => (kept(&path).await.unwrap_or_default(), false),
    };
    let before = found.lines.len();
    let missing: Vec<&str> = (asked.iter().copied())
        .filter(|line| !found.lines.contains_key(*line))
        .collect();
    if missing.is_empty() {
        if !from_ram {
            ram_put(key, &found);
        }
        expand_trimmed(lines, &mut found);
        return found;
    }
    unison(&missing, target, &mut found).await;
    let missed: Vec<&str> = (missing.iter().copied())
        .filter(|line| !found.lines.contains_key(*line))
        .collect();
    for batch in batches(&missed) {
        if !google_batch(batch, target, want_romanise, &mut found).await && batch.len() > 1 {
            // Bisect once on newline drift so one bad line doesn't drop the whole batch.
            let (left, right) = batch.split_at(batch.len() / 2);
            google_batch(left, target, want_romanise, &mut found).await;
            google_batch(right, target, want_romanise, &mut found).await;
        }
    }
    if found.lines.len() > before {
        ram_put(key, &found);
        keep_found(path, &found).await;
    }
    expand_trimmed(lines, &mut found);
    found
}

/// Copies trimmed canonical entries back to any raw untrimmed line variant so caller lookups match.
fn expand_trimmed(lines: &[String], found: &mut Translated) {
    for raw in lines {
        let trimmed = raw.trim();
        if trimmed == raw.as_str() {
            continue;
        }
        if !found.lines.contains_key(raw)
            && let Some(val) = found.lines.get(trimmed).cloned()
        {
            found.lines.insert(raw.clone(), val);
        }
        if !found.romanised.contains_key(raw)
            && let Some(val) = found.romanised.get(trimmed).cloned()
        {
            found.romanised.insert(raw.clone(), val);
        }
    }
}

fn google_dt(batch: &[&str], want_romanise: bool) -> &'static [(&'static str, &'static str)] {
    if want_romanise && batch.iter().any(|l| romanise::online(l)) {
        &[("dt", "t"), ("dt", "rm")]
    } else {
        &[("dt", "t")]
    }
}

/// Translates `batch` via Google, returning `false` only when Google's answer
/// had a different line count than `batch` (newline drift).
async fn google_batch(
    batch: &[&str],
    target: &str,
    want_romanise: bool,
    found: &mut Translated,
) -> bool {
    let text = batch.join("\n");
    let dt = google_dt(batch, want_romanise);
    // Readings come in the same answer only when romanisation is on, so they aren't fetched unused.
    let answer = ask_google(&text, target, dt).await;
    if dt.len() > 1
        && let Some(answer) = &answer
    {
        take_readings(batch, answer, found);
    }
    let translated = match answer.as_ref().and_then(google_text) {
        Some(text) => Some(text),
        None => busy(&text, target).await,
    };
    match translated {
        Some(translated) => take_google(batch, &translated, found),
        None => true,
    }
}

/// Fills in `read`'s blanks for lines in scripts only Google romanises, kept
/// on disk by the exact line set, so a partial hit asks only for what's missing.
pub async fn romanise_online(lines: &[String], read: &mut [String]) {
    let mut seen = HashSet::new();
    let asked: Vec<&str> = (lines.iter().zip(&*read))
        .filter(|(line, read)| read.is_empty() && !is_break(line) && romanise::online(line))
        .map(|(line, _)| line.trim())
        .filter(|line| seen.insert(*line))
        .collect();
    if asked.is_empty() {
        return;
    }
    let key = cache_key("romanised", &asked);
    let path = kept_path(&key);
    let (mut found, from_ram) = match ram_get(&key) {
        Some(hit) => (hit, true),
        None => (kept(&path).await.unwrap_or_default(), false),
    };
    let before = found.lines.len();
    let missing: Vec<&str> = (asked.iter().copied())
        .filter(|line| !found.lines.contains_key(*line))
        .collect();
    if !missing.is_empty() {
        let target = target();
        for batch in batches(&missing) {
            if !romanise_batch(batch, target, &mut found).await && batch.len() > 1 {
                let (left, right) = batch.split_at(batch.len() / 2);
                romanise_batch(left, target, &mut found).await;
                romanise_batch(right, target, &mut found).await;
            }
        }
        if found.lines.len() > before {
            ram_put(key, &found);
            keep_found(path, &found).await;
        }
    } else if !from_ram {
        ram_put(key, &found);
    }
    for (read, line) in read.iter_mut().zip(lines) {
        if read.is_empty()
            && let Some(theirs) = found.romanised.get(line.trim())
        {
            theirs.clone_into(read);
        }
    }
}

/// Asks Google for readings of `batch`, returning `false` only on line-count drift.
async fn romanise_batch(batch: &[&str], target: &str, found: &mut Translated) -> bool {
    let query = [("dt", "rm")];
    let Some(answer) = ask_google(&batch.join("\n"), target, &query).await else {
        return true;
    };
    if take_readings(batch, &answer, found) {
        // Marked asked, read or not, so a whole answer is kept.
        found
            .lines
            .extend(batch.iter().map(|&l| (l.to_owned(), String::new())));
        true
    } else {
        false
    }
}

/// Content-addressed key for `(prefix, asked)` so identical line sets share one entry.
fn cache_key(prefix: &str, asked: &[&str]) -> String {
    let mut hasher = Sha1::new();
    hasher.update(prefix.as_bytes());
    hasher.update([0u8]);
    for line in asked {
        hasher.update(line.as_bytes());
        hasher.update([0u8]);
    }
    format!("{:x}", hasher.finalize())
}

/// Where what's asked for `key` is kept.
fn kept_path(key: &str) -> PathBuf {
    data_dir().join(format!("{key}.json"))
}

/// What was kept at `path` (whole or partial, so retries only ask for missing lines).
async fn kept(path: &Path) -> Option<Translated> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        let kept = settings::read_json_within::<Translated>(&path, MAX_BODY as u64)?;
        settings::touch(&path);
        Some(kept)
    })
    .await
    .ok()
    .flatten()
}

/// Keeps `found` at `path` whenever at least one line was answered.
async fn keep_found(path: PathBuf, found: &Translated) {
    if found.lines.is_empty() {
        return;
    }
    let found = found.clone();
    let kept = tokio::task::spawn_blocking(move || keep(&path, &found)).await;
    if let Ok(Err(e)) = kept {
        log::debug!("could not keep a translation: {e}");
    }
}

async fn unison(asked: &[&str], target: &str, found: &mut Translated) {
    let body = serde_json::json!({ "lines": asked, "to": target }).to_string();
    let request = (http::translate_client().post(UNISON))
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body);
    if let Some(answer) = answer(request).await {
        take_unison(asked, &answer, found);
    }
}

pub fn data_dir() -> PathBuf {
    settings::data_dir().join("translations")
}

fn keep(path: &Path, found: &Translated) -> std::io::Result<()> {
    let dir = data_dir();
    std::fs::create_dir_all(&dir)?;
    settings::try_write_json_gz(path, found)?;
    // The first write of each launch prunes too, so a few songs a session still stay in budget.
    if WRITES
        .fetch_add(1, Ordering::Relaxed)
        .is_multiple_of(PRUNE_EVERY)
    {
        // A write cut short leaves its `.tmp`, pruned as any other.
        let is_kept = |p: &Path| p.extension().is_some_and(|x| x == "json" || x == "tmp");
        settings::prune(
            &dir,
            BUDGET,
            None,
            |p| std::fs::remove_file(p).is_ok(),
            is_kept,
        );
    }
    Ok(())
}

/// Each distinct trimmed sung line once, in order, so trailing spaces don't duplicate API requests.
fn asked(lines: &[String]) -> Vec<&str> {
    let mut seen = HashSet::new();
    (lines.iter().map(|line| line.trim()))
        .filter(|line| !is_break(line) && seen.insert(*line))
        .collect()
}

/// The desktop's display language, as the services name it.
fn target() -> &'static str {
    static TARGET: OnceLock<String> = OnceLock::new();
    TARGET.get_or_init(|| {
        #[cfg(not(windows))]
        {
            // The first tag of `LANG` and the like, which is already the
            // form the services want.
            let tag = crate::platform::locale::ui_languages()
                .split('\0')
                .next()
                .unwrap_or_default()
                .to_owned();
            return language(&tag);
        }
        #[cfg(windows)]
        {
        // LOCALE_NAME_MAX_LENGTH.
        let mut name = [0u16; 85];
        // SAFETY: writes at most the buffer's given length.
        let length = unsafe {
            LCIDToLocaleName(
                u32::from(GetUserDefaultUILanguage()),
                name.as_mut_ptr(),
                name.len() as i32,
                0,
            )
        };
        // The length counts the closing null.
        let length = usize::try_from(length - 1).unwrap_or(0);
        language(&String::from_utf16_lossy(&name[..length]))
        }
    })
}

/// A language tag's language, Chinese by its script, Filipino and Norwegian
/// by the services' names, and English for none.
fn language(tag: &str) -> String {
    let mut parts = tag.split(['-', '_']);
    let language = parts.next().unwrap_or_default().to_ascii_lowercase();
    match language.as_str() {
        "" => "en".to_owned(),
        "zh" if parts
            .any(|p| ["hant", "tw", "hk", "mo"].contains(&p.to_ascii_lowercase().as_str())) =>
        {
            "zh-TW".to_owned()
        }
        "zh" => "zh-CN".to_owned(),
        "nb" | "nn" => "no".to_owned(),
        "fil" => "tl".to_owned(),
        _ => language,
    }
}

/// The body of a successful answer; `None` on any failure, logged.
async fn answer(request: reqwest::RequestBuilder) -> Option<Vec<u8>> {
    let response = (http::send_unless_busy(request).await)
        .and_then(|r| {
            r.error_for_status()
                .map_err(|e| e.without_url().to_string())
        })
        .map_err(|e| log::debug!("translation: {e}"))
        .ok()?;
    http::body(response, MAX_BODY).await.ok()
}

#[derive(Deserialize)]
struct Unison {
    lines: Vec<UnisonLine>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UnisonLine {
    translation: Option<String>,
    romanization: Option<String>,
    #[serde(default = "yes")]
    needs_translation: bool,
}

fn yes() -> bool {
    true
}

/// Better Lyrics' answer, a line each; any other count is a miss.
fn take_unison(asked: &[&str], body: &[u8], found: &mut Translated) {
    let Ok(answer) = serde_json::from_slice::<Unison>(body) else {
        return;
    };
    if answer.lines.len() != asked.len() {
        return;
    }
    for (&line, answer) in asked.iter().zip(answer.lines) {
        match answer.translation {
            // Already in the language asked.
            _ if !answer.needs_translation => found.take(line, line),
            Some(translation) if !translation.trim().is_empty() => found.take(line, &translation),
            _ => {}
        }
        if let Some(read) = answer.romanization.filter(|r| {
            let r = r.trim();
            !r.is_empty() && r != line.trim()
        }) {
            found.romanised.insert(line.to_owned(), read);
        }
    }
}

/// Lines of at most `BATCH_CHARS` together, a long one alone.
fn batches<'a, 'b>(lines: &'b [&'a str]) -> impl Iterator<Item = &'b [&'a str]> {
    let mut rest = lines;
    std::iter::from_fn(move || {
        let (mut taken, mut chars) = (0, 0);
        while let Some(length) = rest.get(taken).map(|line| line.chars().count())
            && (taken == 0 || chars + length < BATCH_CHARS)
        {
            chars += length + 1;
            taken += 1;
        }
        let (batch, after) = rest.split_at(taken);
        rest = after;
        (!batch.is_empty()).then_some(batch)
    })
}

/// Google's answer about `text`, its lines kept apart, with what `dt` asks for.
async fn ask_google(text: &str, target: &str, dt: &[(&str, &str)]) -> Option<Value> {
    let query = [("client", "gtx"), ("sl", "auto"), ("tl", target)];
    let request = (http::translate_client().post(GOOGLE))
        .query(&query)
        .query(dt)
        .form(&[("q", text)]);
    serde_json::from_slice(&answer(request).await?).ok()
}

/// `text` translated by Google's other client, for when the first is busy.
async fn busy(text: &str, target: &str) -> Option<String> {
    let query = [("client", "dict-chrome-ex"), ("sl", "auto"), ("tl", target)];
    let request = (http::translate_client().post(GOOGLE_BUSY))
        .query(&query)
        .form(&[("q", text)]);
    busy_text(&answer(request).await?)
}

/// `[[["translated\n", "original\n", …], …], …]`: the sentences joined.
fn google_text(answer: &Value) -> Option<String> {
    let sentences = answer.get(0)?.as_array()?;
    Some(
        (sentences.iter())
            .filter_map(|s| s.get(0)?.as_str())
            .collect(),
    )
}

/// `[[…, [null, null, null, "reading\n…"]], …]`: the original's readings
/// joined, where Google gave any.
fn google_readings(answer: &Value) -> Option<String> {
    let sentences = answer.get(0)?.as_array()?;
    let read: String = (sentences.iter())
        .filter(|s| s.get(0).is_some_and(Value::is_null))
        .filter_map(|s| s.get(3)?.as_str())
        .collect();
    (!read.is_empty()).then_some(read)
}

/// Google's readings of `batch`, taken only for lines the PC can't
/// romanise; false if they don't come a line each.
fn take_readings(batch: &[&str], answer: &Value, found: &mut Translated) -> bool {
    let Some(read) = google_readings(answer) else {
        return true;
    };
    let read = lines_of(&read);
    if read.len() != batch.len() {
        return false;
    }
    for (&line, read) in batch.iter().zip(read) {
        let read = read.trim();
        if romanise::online(line) && !read.is_empty() && read != line.trim() {
            found.romanised.insert(line.to_owned(), read.to_owned());
        }
    }
    true
}

/// An answer's lines, less the newline closing the last.
fn lines_of(text: &str) -> Vec<&str> {
    text.trim_end_matches('\n').split('\n').collect()
}

/// `[["translated", "language"]]`, or `["translated"]`.
fn busy_text(body: &[u8]) -> Option<String> {
    let answer: Value = serde_json::from_slice(body).ok()?;
    let first = answer.get(0)?;
    first
        .as_str()
        .or_else(|| first.get(0)?.as_str())
        .map(str::to_owned)
}

/// Google's text for `batch`, a line each; returns `false` when counts drift.
fn take_google(batch: &[&str], text: &str, found: &mut Translated) -> bool {
    let answers = lines_of(text);
    if answers.len() != batch.len() {
        return false;
    }
    for (&line, answer) in batch.iter().zip(answers) {
        if !answer.trim().is_empty() {
            found.take(line, answer);
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(lines: &[&str]) -> Vec<String> {
        lines.iter().map(|&l| l.to_owned()).collect()
    }

    fn covers(found: &Translated, asked: &[&str]) -> bool {
        asked.iter().all(|line| found.lines.contains_key(*line))
    }

    #[test]
    fn asks_each_sung_line_once() {
        let lines = owned(&[
            "Line one",
            "",
            "♪",
            "Line two",
            " Line one ",
            "Line one\t",
            "Same here",
        ]);
        assert_eq!(asked(&lines), ["Line one", "Line two", "Same here"]);
        let mut found = Translated::default();
        found.take("Line one", "Ligne un");
        expand_trimmed(&lines, &mut found);
        assert_eq!(
            found.lines.get(" Line one ").map(String::as_str),
            Some("Ligne un")
        );
        assert_eq!(
            found.lines.get("Line one\t").map(String::as_str),
            Some("Ligne un")
        );
    }

    #[test]
    fn skips_google_romanisation_param_when_romanisation_is_off() {
        let arabic = ["مرحبا يا صديقي"];
        assert_eq!(google_dt(&arabic, false), &[("dt", "t")]);
        assert_eq!(google_dt(&arabic, true), &[("dt", "t"), ("dt", "rm")]);
        assert_eq!(google_dt(&["Hello world"], true), &[("dt", "t")]);
    }

    #[tokio::test]
    async fn reads_gzipped_and_plain_cached_translations() {
        let dir = std::env::temp_dir().join(format!("lily-translate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mut big = Translated::default();
        for i in 0..30 {
            big.take(
                &format!("Repeated chorus line number {i} in the original language"),
                &format!("Translated chorus line number {i} for the listener"),
            );
        }

        let gz_path = dir.join("gz.json");
        settings::try_write_json_gz(&gz_path, &big).unwrap();
        assert_eq!(kept(&gz_path).await, Some(big.clone()));

        // Uncompressed legacy files still read back cleanly, including partial entries.
        let plain_path = dir.join("legacy.json");
        std::fs::write(&plain_path, serde_json::to_vec(&big).unwrap()).unwrap();
        assert_eq!(kept(&plain_path).await, Some(big));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn names_windows_language_as_the_services_do() {
        assert_eq!(language("en-GB"), "en");
        assert_eq!(language("pt-BR"), "pt");
        assert_eq!(language("zh-Hant-TW"), "zh-TW");
        assert_eq!(language("zh-HK"), "zh-TW");
        assert_eq!(language("zh-CN"), "zh-CN");
        assert_eq!(language("nb-NO"), "no");
        assert_eq!(language("fil-PH"), "tl");
        assert_eq!(language(""), "en");
    }

    #[test]
    fn takes_better_lyrics_answer_a_line_each() {
        let asked = ["Я иду", "Hello", "Свет"];
        let body = br#"{"lines":[{"translation":"I'm walking","romanization":"YA idu","needsTranslation":true},{"translation":"Hello","romanization":null,"needsTranslation":false},{"translation":null,"romanization":null}],"detectedLang":"ru"}"#;
        let mut found = Translated::default();
        take_unison(&asked, body, &mut found);
        assert_eq!(found.lines.len(), 2, "the third missed");
        assert_eq!(found.lines["Я иду"], "I'm walking");
        assert_eq!(found.lines["Hello"], "", "already in the language");
        assert_eq!(found.romanised["Я иду"], "YA idu");
        assert!(!covers(&found, &asked));
        let mut none = Translated::default();
        take_unison(&asked[..2], body, &mut none);
        assert_eq!(none, Translated::default(), "another count");
    }

    #[test]
    fn joins_googles_sentences_into_the_lines_asked() {
        let body = r#"[[["I'm walking home\n","Я иду домой\n",null,null,3],["A light. ","Свет. ",null,null,3],["And more.\n","И ещё.\n",null,null,3],["Love","Любовь",null,null,10]],null,"ru"]"#;
        let text = google_text(&serde_json::from_str(body).unwrap()).unwrap();
        let batch = ["Я иду домой", "Свет. И ещё.", "Любовь"];
        let mut found = Translated::default();
        take_google(&batch, &text, &mut found);
        assert_eq!(found.lines["Свет. И ещё."], "A light. And more.");
        assert!(covers(&found, &batch));
        let mut short = Translated::default();
        take_google(&batch[..2], &text, &mut short);
        assert!(short.lines.is_empty(), "another count");
        assert_eq!(
            busy_text(br#"[["Hi, friend","es"]]"#).unwrap(),
            "Hi, friend"
        );
        assert_eq!(busy_text(br#"["Hi"]"#).unwrap(), "Hi");
    }

    #[test]
    fn takes_googles_readings_only_for_scripts_the_pc_cant_read() {
        let answer: Value = serde_json::from_str(r#"[[["Hello my friend\n","مرحبا يا صديقي\n",null,null,3],["Peace","мир",null,null,3],[null,null,null,"marhaban ya sadiqi\nmir"]],null,"ar"]"#).unwrap();
        assert_eq!(google_text(&answer).unwrap(), "Hello my friend\nPeace");
        let batch = ["مرحبا يا صديقي", "мир"];
        let mut found = Translated::default();
        assert!(take_readings(&batch, &answer, &mut found));
        assert_eq!(found.romanised.len(), 1, "Cyrillic is read on the PC");
        assert_eq!(found.romanised["مرحبا يا صديقي"], "marhaban ya sadiqi");
        let mut short = Translated::default();
        assert!(
            !take_readings(&batch[..1], &answer, &mut short),
            "another count"
        );
        assert!(short.romanised.is_empty());
        let none: Value = serde_json::from_str(r#"[null,null,"en"]"#).unwrap();
        assert!(take_readings(&batch, &none, &mut short), "nothing to read");
        let only: Value =
            serde_json::from_str(r#"[[[null,null,null,"namaste dost\n"]],null,"hi"]"#).unwrap();
        assert_eq!(google_readings(&only).unwrap(), "namaste dost\n");
    }

    #[test]
    fn batches_lines_by_length() {
        let long = "x".repeat(BATCH_CHARS);
        let lines = ["a", "b", &long, "c"];
        let batches: Vec<_> = batches(&lines).collect();
        assert_eq!(batches, [&lines[..2], &lines[2..3], &lines[3..]]);
        // By characters, not their bytes.
        let wide = "あ".repeat(BATCH_CHARS / 2);
        let lines = [wide.as_str(), "b"];
        assert_eq!(super::batches(&lines).count(), 1);
    }

    #[tokio::test]
    #[ignore = "asks the translation services"]
    async fn live_services_translate() {
        let lines = owned(&["Я иду домой по тихой улице", "Над рекой горит зелёный свет"]);
        let mut found = Translated::default();
        let asked = asked(&lines);
        unison(&asked, "en", &mut found).await;
        println!("Better Lyrics: {found:?}");
        assert!(covers(&found, &asked));
        let mut google_found = Translated::default();
        let answer = ask_google(&asked.join("\n"), "en", &[("dt", "t")]).await;
        let text = google_text(&answer.unwrap()).unwrap();
        take_google(&asked, &text, &mut google_found);
        println!("Google: {google_found:?}");
        assert!(covers(&google_found, &asked));
    }
}
