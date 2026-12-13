//! The signed-in account's saved data (Home, sidebar, pages, visitor ID, renewal),
//! dropped on signing in or out; also the client version, which outlives it.

use std::{
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use super::{data_dir, read_json, save_json, write_atomic};
use crate::api::{HomeChip, Section};

fn home_path() -> PathBuf {
    data_dir().join("home.json")
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

#[derive(Serialize, Deserialize)]
struct SavedHome {
    sections: Vec<Section>,
    #[serde(default)]
    chips: Vec<HomeChip>,
    #[serde(default)]
    fetched_at: u64,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    region: Option<String>,
}

impl SavedHome {
    fn matches_locale(&self, language: &str, region: Option<&str>) -> bool {
        self.language.as_deref() == Some(language) && self.region.as_deref() == region
    }
}

/// The saved feed's shelves and mood chips.
pub type SavedFeed = (Vec<Section>, Vec<HomeChip>);

fn load_saved_home_from(path: &Path) -> Option<SavedHome> {
    read_json::<SavedHome>(path).filter(|saved| !saved.sections.is_empty())
}

/// The signed-in feed as it last loaded in full, in this locale only, for
/// when YouTube refuses a fresh one while the rest of the account works.
pub fn load_home_for(language: &str, region: Option<&str>) -> Option<SavedFeed> {
    load_home_from(&home_path(), language, region)
}

fn load_home_from(path: &Path, language: &str, region: Option<&str>) -> Option<SavedFeed> {
    let saved = load_saved_home_from(path)?;
    saved
        .matches_locale(language, region)
        .then_some((saved.sections, saved.chips))
}

/// The saved signed-in Home, should it match the locale and be within `ttl`.
pub fn fresh_saved_home(
    language: &str,
    region: Option<&str>,
    ttl: Duration,
) -> Option<(SavedFeed, u64)> {
    fresh_saved_home_at(&home_path(), language, region, ttl, unix_now())
}

fn fresh_saved_home_at(
    path: &Path,
    language: &str,
    region: Option<&str>,
    ttl: Duration,
    now: u64,
) -> Option<(SavedFeed, u64)> {
    let saved = load_saved_home_from(path)?;
    let same_locale = saved.matches_locale(language, region);
    let fresh = !ttl.is_zero()
        && saved.fetched_at > 0
        && now >= saved.fetched_at
        && now - saved.fetched_at < ttl.as_secs();
    (same_locale && fresh).then_some(((saved.sections, saved.chips), saved.fetched_at))
}

pub fn save_home_for((sections, chips): SavedFeed, language: &str, region: Option<&str>) {
    let saved = SavedHome {
        sections,
        chips,
        fetched_at: unix_now(),
        language: Some(language.to_owned()),
        region: region.map(str::to_owned),
    };
    save_json(&home_path(), &saved, "the home feed");
}

/// Drops the saved feed alone, leaving `pages-locale.txt`.
pub fn remove_home() {
    let _ = std::fs::remove_file(home_path());
}

/// Drops what belongs to the account signed in when it was saved. The visitor
/// ID goes with the switch itself, guarded against a newer one.
pub fn remove_account_data() {
    super::pages::remove_pages();
    super::radar::remove_radar();
    super::library_artists::LibraryArtistsDisk::remove();
    let dir = data_dir();
    // `sign-in-renewed` only seeds an old single-login file's renewal time.
    for path in [
        home_path(),
        library_path(),
        account_checked_path(),
        dir.join("premium-check.json"),
        dir.join("sign-in-renewed"),
    ] {
        let _ = std::fs::remove_file(path);
    }
}

/// Empty marker file whose mtime records when the account photo was last checked.
fn account_checked_path() -> PathBuf {
    data_dir().join("account-checked")
}

/// True when `every` has elapsed since the last account photo check (or never checked).
pub fn account_check_due(every: Duration) -> bool {
    time_left(&account_checked_path(), every).is_zero()
}

pub fn save_account_checked() {
    if let Err(e) = write_atomic(&account_checked_path(), &[]) {
        log::warn!("could not save when the account photo was checked: {e}");
    }
}

/// How long until the file at `path` was modified `every` ago; none once it
/// was, or should it be missing.
pub fn time_left(path: &Path, every: Duration) -> Duration {
    let at = std::fs::metadata(path).and_then(|m| m.modified());
    due_after(at.ok(), SystemTime::now(), every)
}

fn due_after(modified: Option<SystemTime>, now: SystemTime, every: Duration) -> Duration {
    // One ahead of now was kept under a clock since put back, so says nothing.
    modified
        .and_then(|at| now.duration_since(at).ok())
        .map_or(Duration::ZERO, |since| every.saturating_sub(since))
}

fn library_path() -> PathBuf {
    data_dir().join("library.json")
}

/// The sidebar's playlists as they last loaded, shown at once on the next start.
pub fn load_library() -> Vec<crate::api::Card> {
    read_json(&library_path()).unwrap_or_default()
}

pub fn save_library(cards: &[crate::api::Card]) {
    save_json(&library_path(), &cards, "the sidebar's playlists");
}

/// Each run saves a fresh visitor ID, so only a copy left closed this long
/// finds its saved one too old to send.
const VISITOR_FOR: Duration = Duration::from_secs(24 * 60 * 60);

fn visitor_path() -> PathBuf {
    data_dir().join("visitor.txt")
}

/// The visitor ID the last run fetched, while under a day old by the file's
/// time; checked, as it goes into a request header.
pub fn load_visitor() -> Option<String> {
    let (id, age) = read_with_age(&visitor_path())?;
    usable_visitor(id, age)
}

/// A small text file and how long since it was written.
fn read_with_age(path: &Path) -> Option<(String, Duration)> {
    let age = std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .elapsed()
        .ok()?;
    Some((std::fs::read_to_string(path).ok()?, age))
}

fn client_version_path() -> PathBuf {
    data_dir().join("client-version.txt")
}

/// YouTube Music's client version the last check found, and when by the file's
/// time; checked by its user, as it goes into a request header.
pub fn load_client_version() -> Option<(String, Duration)> {
    read_with_age(&client_version_path()).filter(|(version, _)| version.len() <= 64)
}

pub fn save_client_version(version: &str) {
    if let Err(e) = write_atomic(&client_version_path(), version.as_bytes()) {
        log::warn!("could not save the client version: {e}");
    }
}

fn usable_visitor(id: String, age: Duration) -> Option<String> {
    let plausible = (1..=1024).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_graphic());
    (plausible && age < VISITOR_FOR).then_some(id)
}

pub fn save_visitor(id: &str) {
    if let Err(e) = write_atomic(&visitor_path(), id.as_bytes()) {
        log::warn!("could not save the visitor ID: {e}");
    }
}

pub fn remove_visitor() {
    let _ = std::fs::remove_file(visitor_path());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_visitor_stands_in_for_a_day_only() {
        let usable = |id: &str, age| usable_visitor(id.into(), age);
        let minute = Duration::from_secs(60);
        assert_eq!(usable("Cgt%3D", minute).as_deref(), Some("Cgt%3D"));
        assert_eq!(usable("Cgt%3D", VISITOR_FOR), None);
        assert_eq!(usable("a\r\nb", minute), None, "not a header value");
        assert_eq!(usable("", minute), None);
    }

    #[test]
    fn renews_an_interval_after_the_last() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(10_000);
        let hour = Duration::from_secs(3_600);
        let minutes = |m: u64| Duration::from_secs(m * 60);
        assert_eq!(due_after(None, now, hour), Duration::ZERO, "never renewed");
        assert_eq!(due_after(Some(now - minutes(10)), now, hour), minutes(50));
        assert_eq!(due_after(Some(now - 2 * hour), now, hour), Duration::ZERO);
        assert_eq!(
            due_after(Some(now + 24 * hour), now, hour),
            Duration::ZERO,
            "kept under a clock since put back"
        );
    }

    #[test]
    fn home_feed_survives_saving() {
        use crate::api::{Card, CardKind, CardLayout, QueueMode, Section, Track};
        let track = Track {
            id: "44zDzdf08s4".into(),
            title: "Matt Hardy 999".into(),
            thumb: Some("https://lh3.googleusercontent.com/x".into()),
            video: true,
            ..Default::default()
        };
        let sections = vec![
            Section::Cards {
                title: "Listen again".into(),
                cards: vec![Card {
                    kind: CardKind::Song,
                    id: track.id.clone(),
                    title: track.title.clone(),
                    subtitle: "Song".into(),
                    thumb: None,
                    track: Some(Box::new(track.clone())),
                }],
                layout: CardLayout::Carousel,
            },
            Section::Tracks {
                title: "Quick picks".into(),
                tracks: vec![track],
                mode: QueueMode::Section,
                numbered: false,
            },
        ];
        let json = serde_json::to_vec(&sections).unwrap();
        let back: Vec<Section> = serde_json::from_slice(&json).unwrap();
        let Section::Cards {
            title,
            cards,
            layout,
        } = &back[0]
        else {
            panic!("expected cards")
        };
        assert_eq!(title, "Listen again");
        assert_eq!(*layout, CardLayout::Carousel);
        assert_eq!(cards[0].kind, CardKind::Song);
        assert!(cards[0].track.as_deref().is_some_and(|t| t.video));
        assert!(matches!(
            &back[1],
            Section::Tracks {
                mode: QueueMode::Section,
                ..
            }
        ));
    }

    #[test]
    fn fresh_saved_home_checks_locale_ttl_and_legacy_files() {
        use crate::api::{QueueMode, Section, Track};
        let dir = std::env::temp_dir().join(format!("lily-home-ttl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("home.json");
        let sections = vec![Section::Tracks {
            title: "Quick picks".into(),
            tracks: vec![Track::default()],
            mode: QueueMode::Section,
            numbered: false,
        }];
        let now = 1_750_000_000;
        let ttl = Duration::from_secs(30 * 60);
        let chip = HomeChip {
            title: "Relax".into(),
            params: "ggMRelax".into(),
        };
        let saved = SavedHome {
            sections: sections.clone(),
            chips: vec![chip.clone()],
            fetched_at: now - 60,
            language: Some("en".into()),
            region: Some("GB".into()),
        };
        save_json(&file, &saved, "test home");
        let ((_, chips), fetched_at) =
            fresh_saved_home_at(&file, "en", Some("GB"), ttl, now).unwrap();
        assert_eq!(fetched_at, now - 60);
        assert_eq!(
            chips,
            std::slice::from_ref(&chip),
            "the mood chips come back with the feed"
        );
        assert!(fresh_saved_home_at(&file, "ja", Some("GB"), ttl, now).is_none());
        assert!(fresh_saved_home_at(&file, "en", Some("US"), ttl, now).is_none());
        assert!(fresh_saved_home_at(&file, "en", None, ttl, now).is_none());
        assert!(fresh_saved_home_at(&file, "en", Some("GB"), ttl, now + 30 * 60).is_none());

        // fallback load_home_for requires an exact locale match too
        let (_, fallback_chips) = load_home_from(&file, "en", Some("GB")).unwrap();
        assert_eq!(fallback_chips, [chip]);
        assert!(load_home_from(&file, "ja", Some("GB")).is_none());
        assert!(load_home_from(&file, "en", None).is_none());

        // expired matching-locale feed still works as a fallback when YouTube refuses home
        let expired = SavedHome {
            sections: sections.clone(),
            chips: Vec::new(),
            fetched_at: now - 60 * 60,
            language: Some("en".into()),
            region: None,
        };
        save_json(&file, &expired, "expired home");
        assert!(fresh_saved_home_at(&file, "en", None, ttl, now).is_none());
        assert!(load_home_from(&file, "en", None).is_some());
        assert!(load_home_from(&file, "ja", None).is_none());

        // legacy home files without an effective hl never match either loader
        let legacy_no_lang = SavedHome {
            sections: sections.clone(),
            chips: Vec::new(),
            fetched_at: now - 60,
            language: None,
            region: None,
        };
        save_json(&file, &legacy_no_lang, "legacy home without language");
        assert!(fresh_saved_home_at(&file, "en", None, ttl, now).is_none());
        assert!(load_home_from(&file, "en", None).is_none());

        // legacy bare Vec<Section> files are rejected by both loaders
        save_json(&file, &sections, "legacy bare home");
        assert!(fresh_saved_home_at(&file, "en", None, ttl, now).is_none());
        assert!(load_home_from(&file, "en", None).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
