// manual text search across lyrics sites and fetching a chosen record by ID

use std::time::Duration;

pub use super::sites::SearchResult;
use super::{Lyrics, Source, matching, sites};
use crate::api::Track;

// typed queries past this many chars only earn a refused URL
const MAX_QUERY: usize = 300;

/// Only LRCLIB and NetEase load a hand-picked record, by a numeric id of 20 digits at most.
pub fn is_valid_record(source: Source, record: &str) -> bool {
    matches!(source, Source::Lrclib | Source::NetEase)
        && (1..=20).contains(&record.len())
        && record.bytes().all(|b| b.is_ascii_digit())
}

// pre-fills the search box with the song's cleaned title and main artist
pub fn names(track: &Track) -> (String, String) {
    let title = matching::title(matching::song_title(track));
    let artist = matching::artist(track).unwrap_or_else(|| track.artist_names());
    (title, artist)
}

// queries LRCLIB and NetEase concurrently, failing only if both sites fail
pub async fn results(title: &str, artist: &str) -> Result<Vec<SearchResult>, String> {
    let (title, artist) = (capped(title), capped(artist));
    results_with(
        sites::lrclib_search(title, artist),
        sites::netease_search(title, artist),
    )
    .await
}

fn capped(text: &str) -> &str {
    text.char_indices()
        .nth(MAX_QUERY)
        .map_or(text, |(end, _)| &text[..end])
}

// refetches one manually picked search result; each site checks the record id itself
pub async fn by_record(record: &str, source: Source) -> Option<Lyrics> {
    match source {
        Source::Lrclib => fetch_record(Duration::from_secs(7), sites::lrclib_record(record)).await,
        Source::NetEase => {
            fetch_record(Duration::from_secs(4), sites::netease_record(record)).await
        }
        _ => None,
    }
}

async fn results_with<L, N>(lrclib: L, netease: N) -> Result<Vec<SearchResult>, String>
where
    L: Future<Output = Result<Vec<SearchResult>, String>>,
    N: Future<Output = Result<Vec<SearchResult>, String>>,
{
    let (first, second) = tokio::join!(lrclib, netease);
    merge_results(first, second)
}

fn merge_results(
    lrclib: Result<Vec<SearchResult>, String>,
    netease: Result<Vec<SearchResult>, String>,
) -> Result<Vec<SearchResult>, String> {
    let mut found = match (lrclib, netease) {
        (Ok(mut first), Ok(second)) => {
            first.extend(second);
            first
        }
        (Ok(found), Err(_)) | (Err(_), Ok(found)) => found,
        (Err(err), Err(_)) => return Err(err),
    };
    found.retain(|item| item.lyrics.within_limits());
    Ok(found)
}

async fn fetch_record<F>(deadline: Duration, fetch: F) -> Option<Lyrics>
where
    F: Future<Output = Option<Lyrics>>,
{
    tokio::time::timeout(deadline, fetch)
        .await
        .ok()
        .flatten()
        .filter(Lyrics::within_limits)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::sync::Barrier;

    use super::*;
    use crate::api::{ArtistRef, lyrics::formats};

    fn track(title: &str, artists: &[&str], video: bool) -> Track {
        Track {
            id: "dQw4w9WgXcQ".into(),
            title: title.into(),
            artists: artists
                .iter()
                .map(|&name| ArtistRef {
                    id: None,
                    name: name.into(),
                })
                .collect(),
            video,
            ..Track::default()
        }
    }

    fn hit(source: Source, record: &str, lines: Vec<String>) -> SearchResult {
        SearchResult {
            source,
            record: record.into(),
            title: "Song".into(),
            artist: "Band".into(),
            duration: Some(200),
            lyrics: Lyrics {
                lines,
                source: source.label().into(),
                ..Lyrics::default()
            },
        }
    }

    #[test]
    fn names_strips_video_artist_prefix_and_packaging() {
        let video = track(
            "Rick Astley - Never Gonna Give You Up (Official Video) [4K]",
            &["Rick Astley"],
            true,
        );
        assert_eq!(
            names(&video),
            ("Never Gonna Give You Up".into(), "Rick Astley".into())
        );

        // unrelated prefix stays put when it doesn't match any credited artist
        let other_prefix = track("Cover - Some Song (Lyrics)", &["Band"], true);
        assert_eq!(
            names(&other_prefix),
            ("Cover - Some Song".into(), "Band".into())
        );

        let song = track(
            "Song (feat. Guest) (Official Audio)",
            &["Band - Topic", "Guest"],
            false,
        );
        assert_eq!(names(&song), ("Song".into(), "Band".into()));

        // regular songs keep "Artist - Title" untouched since only videos strip it
        let non_video = track("Band - Song (Official Video)", &["Band"], false);
        assert_eq!(names(&non_video), ("Band - Song".into(), "Band".into()));

        let bare_topic = track("Song", &[" - Topic", "Backup"], false);
        assert_eq!(names(&bare_topic), ("Song".into(), "Backup".into()));
    }

    #[test]
    fn caps_typed_queries_and_record_ids() {
        assert_eq!(capped("short"), "short");
        let long = "é".repeat(MAX_QUERY + 5);
        assert_eq!(capped(&long).chars().count(), MAX_QUERY);
        assert!(is_valid_record(Source::Lrclib, &"9".repeat(20)));
        assert!(!is_valid_record(Source::Lrclib, &"9".repeat(21)));
    }

    #[tokio::test]
    async fn results_merges_concurrently_and_only_errors_if_both_fail() {
        let lrclib_hit = hit(Source::Lrclib, "1", vec!["Alpha".into()]);
        let netease_hit = hit(Source::NetEase, "2", vec!["Beta".into()]);
        let over_limit = hit(
            Source::Lrclib,
            "3",
            vec!["x".into(); formats::MAX_LINES + 1],
        );

        // barrier proves both site futures run concurrently inside tokio::join!
        let barrier = Arc::new(Barrier::new(2));
        let b1 = Arc::clone(&barrier);
        let b2 = Arc::clone(&barrier);
        let (l_ok, n_ok, bad) = (lrclib_hit.clone(), netease_hit.clone(), over_limit);
        let merged = tokio::time::timeout(
            Duration::from_secs(2),
            results_with(
                async move {
                    b1.wait().await;
                    Ok(vec![l_ok, bad])
                },
                async move {
                    b2.wait().await;
                    Ok(vec![n_ok])
                },
            ),
        )
        .await
        .expect("searches should run concurrently")
        .unwrap();
        assert_eq!(merged, [lrclib_hit.clone(), netease_hit.clone()]);

        let only_netease = results_with(async { Err("lrclib down".into()) }, async {
            Ok(vec![netease_hit.clone()])
        })
        .await
        .unwrap();
        assert_eq!(only_netease, [netease_hit]);

        // an empty Ok from one site still counts as a successful search
        let empty_ok = results_with(async { Ok(Vec::new()) }, async {
            Err("netease down".into())
        })
        .await
        .unwrap();
        assert!(empty_ok.is_empty());

        let both_err = results_with(async { Err("lrclib down".into()) }, async {
            Err("netease down".into())
        })
        .await;
        assert_eq!(both_err, Err("lrclib down".into()));
    }

    #[tokio::test]
    async fn by_record_guards_sources_ids_limits_and_timeouts() {
        for source in [
            Source::YouTube,
            Source::BetterLyrics,
            Source::SpicyLyrics,
            Source::LrcRed,
            Source::QqMusic,
            Source::KuGou,
            Source::Captions,
        ] {
            assert_eq!(by_record("42", source).await, None);
        }

        // non-digit record IDs bail out locally before making any request
        for bad in ["", "12a", "../42", " 42"] {
            assert_eq!(by_record(bad, Source::Lrclib).await, None);
            assert_eq!(by_record(bad, Source::NetEase).await, None);
        }

        let valid = Lyrics::plain("Hello", Source::Lrclib.label().into());
        assert_eq!(
            fetch_record(Duration::from_secs(1), async { Some(valid.clone()) }).await,
            Some(valid)
        );
        let too_many = Lyrics {
            lines: vec!["x".into(); formats::MAX_LINES + 1],
            source: Source::Lrclib.label().into(),
            ..Lyrics::default()
        };
        assert_eq!(
            fetch_record(Duration::from_secs(1), async { Some(too_many) }).await,
            None
        );
        assert_eq!(
            fetch_record(Duration::from_millis(10), std::future::pending()).await,
            None
        );
    }
}
