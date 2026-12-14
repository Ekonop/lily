//! SponsorBlock client and disk cache (`sponsor.ajay.app`, CC BY-NC-SA 4.0).
//! Sends only a 5-hex SHA-256 prefix of the video ID, never the ID itself.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU32, AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use crate::api::Track;

pub const HOST: &str = "sponsor.ajay.app";
pub const SITE_URL: &str = "https://sponsor.ajay.app";
pub const PREFIX_LEN: usize = 5;
/// Streamed entries stay fresh for a week; downloaded ones never expire.
pub const FRESH_FOR_SECS: u64 = 7 * 24 * 60 * 60;
/// Non-downloaded videos kept in the gzipped disk cache.
pub const CACHE_LIMIT: usize = 1_000;
/// A marked video may have been trimmed slightly since the segment was added.
pub const LENGTH_SLACK_SECS: f64 = 2.0;
/// Only skip a segment right near its start, never when seeking mid-segment.
pub const SKIP_REACH_SECS: f64 = 2.0;

const MAX_BODY: usize = 4 * 1024 * 1024;
const MAX_CACHE_BYTES: u64 = 4 * 1024 * 1024;

/// SponsorBlock categories, using the exact names its API expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentCategory {
    MusicOfftopic,
    Sponsor,
    Selfpromo,
    Interaction,
    Intro,
    Outro,
}

impl SegmentCategory {
    pub const ALL: [Self; 6] = [
        Self::MusicOfftopic,
        Self::Sponsor,
        Self::Selfpromo,
        Self::Interaction,
        Self::Intro,
        Self::Outro,
    ];

    pub fn api_name(self) -> &'static str {
        match self {
            Self::MusicOfftopic => "music_offtopic",
            Self::Sponsor => "sponsor",
            Self::Selfpromo => "selfpromo",
            Self::Interaction => "interaction",
            Self::Intro => "intro",
            Self::Outro => "outro",
        }
    }

    pub fn from_api_name(name: &str) -> Option<Self> {
        match name {
            "music_offtopic" => Some(Self::MusicOfftopic),
            "sponsor" => Some(Self::Sponsor),
            "selfpromo" => Some(Self::Selfpromo),
            "interaction" => Some(Self::Interaction),
            "intro" => Some(Self::Intro),
            "outro" => Some(Self::Outro),
            _ => None,
        }
    }

    /// Only non-music parts of music videos are on by default.
    pub fn defaults() -> HashSet<Self> {
        HashSet::from([Self::MusicOfftopic])
    }

    /// Non-music parts are for music videos; everything else is for episodes.
    pub fn for_episodes(self) -> bool {
        self != Self::MusicOfftopic
    }

    pub fn for_music_videos(self) -> bool {
        self == Self::MusicOfftopic
    }

    // One bit per category so cached entries store `asked` in a single byte.
    pub const fn bit(self) -> u8 {
        1 << (self as u8)
    }

    /// Categories that apply to `track`: music videos and podcast episodes only.
    pub fn applicable(track: &Track, enabled: &HashSet<Self>) -> HashSet<Self> {
        if !(track.video || track.is_episode())
            || track.upload
            || track.is_local()
            || !crate::api::is_video_id(&track.id)
        {
            return HashSet::new();
        }
        let episode = track.is_episode();
        enabled
            .iter()
            .copied()
            .filter(|c| {
                if episode {
                    c.for_episodes()
                } else {
                    c.for_music_videos()
                }
            })
            .collect()
    }
}

/// A part to skip, in seconds of the video it was fetched for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SkipSegment {
    pub category: SegmentCategory,
    pub start: f64,
    pub end: f64,
    /// Video length when marked, if SponsorBlock gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub length: Option<f64>,
}

/// First `PREFIX_LEN` lowercase hex digits of the video ID's SHA-256 digest.
pub fn hash_prefix(video_id: &str) -> String {
    let mut out = format!("{:x}", Sha256::digest(video_id.as_bytes()));
    out.truncate(PREFIX_LEN);
    out
}

/// Prefix lookup URL with sorted categories, keeping the full ID private.
pub fn request_url(video_id: &str, categories: &HashSet<SegmentCategory>) -> Option<Url> {
    if video_id.is_empty() || categories.is_empty() {
        return None;
    }
    let mut url = Url::parse(&format!(
        "https://{HOST}/api/skipSegments/{}",
        hash_prefix(video_id)
    ))
    .ok()?;
    let mut names: Vec<&str> = categories.iter().map(|c| c.api_name()).collect();
    names.sort_unstable();
    {
        let mut query = url.query_pairs_mut();
        for name in names {
            query.append_pair("category", name);
        }
        query.append_pair("actionType", "skip");
    }
    Some(url)
}

#[derive(Deserialize)]
struct BucketVideo<'a> {
    #[serde(rename = "videoID", default, borrow)]
    video_id: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    segments: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct RawSegment<'a> {
    #[serde(default)]
    segment: Vec<f64>,
    #[serde(default, borrow)]
    category: Cow<'a, str>,
    #[serde(rename = "actionType", default, borrow)]
    action_type: Option<Cow<'a, str>>,
    #[serde(rename = "videoDuration")]
    video_duration: Option<f64>,
}

/// Parses this video's skip segments in start order, skipping unrelated bucket
/// siblings untouched and keeping overlaps separate for category toggles.
pub fn parse_segments(bytes: &[u8], video_id: &str) -> Result<Vec<SkipSegment>, String> {
    let bucket: Vec<BucketVideo<'_>> =
        serde_json::from_slice(bytes).map_err(|e| format!("bad SponsorBlock response: {e}"))?;
    let Some(raw_segments) = bucket
        .into_iter()
        .find(|v| v.video_id.as_deref() == Some(video_id))
        .and_then(|v| v.segments)
    else {
        return Ok(Vec::new());
    };
    let segments: Vec<RawSegment<'_>> = serde_json::from_str(raw_segments.get())
        .map_err(|e| format!("bad SponsorBlock response: {e}"))?;
    let mut found: Vec<SkipSegment> = segments
        .into_iter()
        .filter_map(|raw| {
            if raw.action_type.as_deref().unwrap_or("skip") != "skip" {
                return None;
            }
            let category = SegmentCategory::from_api_name(&raw.category)?;
            let [start, end] = raw.segment.as_slice() else {
                return None;
            };
            if !start.is_finite() || !end.is_finite() || *start < 0.0 || start >= end {
                return None;
            }
            let length = raw.video_duration.filter(|&d| d.is_finite() && d > 0.0);
            Some(SkipSegment {
                category,
                start: *start,
                end: *end,
                length,
            })
        })
        .collect();
    found.sort_by(|a, b| a.start.total_cmp(&b.start));
    Ok(found)
}

/// Merges overlapping or touching segments, keeping the first segment's category.
pub fn joined(segments: &[SkipSegment]) -> Vec<SkipSegment> {
    let ordered: Cow<'_, [SkipSegment]> = if segments.is_sorted_by(|a, b| a.start <= b.start) {
        Cow::Borrowed(segments)
    } else {
        let mut copy = segments.to_vec();
        copy.sort_by(|a, b| a.start.total_cmp(&b.start));
        Cow::Owned(copy)
    };
    let mut out: Vec<SkipSegment> = Vec::with_capacity(ordered.len());
    for seg in ordered.iter() {
        if let Some(last) = out.last_mut()
            && seg.start <= last.end
        {
            last.end = last.end.max(seg.end);
        } else {
            out.push(seg.clone());
        }
    }
    out
}

/// Keeps enabled categories matching `duration` and merges any overlaps.
pub fn active_segments(
    segments: &[SkipSegment],
    wanted: &HashSet<SegmentCategory>,
    duration: f64,
) -> Vec<SkipSegment> {
    let filtered: Vec<SkipSegment> = segments
        .iter()
        .filter(|s| {
            wanted.contains(&s.category)
                && (duration <= 0.0
                    || s.length
                        .is_none_or(|len| (len - duration).abs() <= LENGTH_SLACK_SECS))
        })
        .cloned()
        .collect();
    joined(&filtered)
}

/// Unix epoch seconds until which SponsorBlock requests are suppressed after HTTP 429/5xx.
static RETRY_AFTER: AtomicU64 = AtomicU64::new(0);
static CONSECUTIVE_FAILS: AtomicU32 = AtomicU32::new(0);
/// Exponential backoff schedule on HTTP 429 / 5xx: 60 s -> 5 min -> 15 min.
const BACKOFF_SECS: [u64; 3] = [60, 5 * 60, 15 * 60];

fn record_backoff(now: u64) -> u64 {
    let prev = CONSECUTIVE_FAILS
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            Some(n.saturating_add(1))
        })
        .unwrap_or(0);
    let delay = BACKOFF_SECS[(prev as usize).min(BACKOFF_SECS.len() - 1)];
    RETRY_AFTER.fetch_max(now.saturating_add(delay), Ordering::Relaxed);
    delay
}

fn reset_backoff() {
    CONSECUTIVE_FAILS.store(0, Ordering::Relaxed);
    RETRY_AFTER.store(0, Ordering::Relaxed);
}

/// Asks SponsorBlock for `video_id`; HTTP 404 means no known segments.
pub async fn fetch(
    video_id: &str,
    categories: &HashSet<SegmentCategory>,
) -> Result<Vec<SkipSegment>, String> {
    let Some(url) = request_url(video_id, categories) else {
        return Ok(Vec::new());
    };
    let now = SegmentMemory::now_secs();
    let retry_after = RETRY_AFTER.load(Ordering::Relaxed);
    if now < retry_after {
        return Err(format!(
            "SponsorBlock temporarily backed off ({}s left)",
            retry_after - now
        ));
    }
    let request = crate::http::sponsorblock_client().get(url);
    let response = crate::http::send_unless_busy(request).await?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        reset_backoff();
        return Ok(Vec::new());
    }
    if status == reqwest::StatusCode::TOO_MANY_REQUESTS || status.is_server_error() {
        let delay = record_backoff(SegmentMemory::now_secs());
        return Err(format!(
            "SponsorBlock returned HTTP {} (backing off {}s)",
            status.as_u16(),
            delay
        ));
    }
    if !status.is_success() {
        return Err(format!("SponsorBlock returned HTTP {}", status.as_u16()));
    }
    reset_backoff();
    let bytes = crate::http::body(response, MAX_BODY).await?;
    parse_segments(&bytes, video_id)
}

// Compact 1-byte bitmask of `SegmentCategory` that serialises as a JSON array.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CategoryMask(u8);

impl CategoryMask {
    pub fn from_set(categories: &HashSet<SegmentCategory>) -> Self {
        let mut bits = 0u8;
        for &cat in categories {
            bits |= cat.bit();
        }
        Self(bits)
    }

    pub const fn contains(self, category: SegmentCategory) -> bool {
        (self.0 & category.bit()) != 0
    }

    pub const fn insert(&mut self, category: SegmentCategory) {
        self.0 |= category.bit();
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl Serialize for CategoryMask {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        let mut seq = serializer.serialize_seq(Some(self.0.count_ones() as usize))?;
        for cat in SegmentCategory::ALL {
            if self.contains(cat) {
                seq.serialize_element(&cat)?;
            }
        }
        seq.end()
    }
}

impl<'de> Deserialize<'de> for CategoryMask {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MaskVisitor;

        impl<'de> serde::de::Visitor<'de> for MaskVisitor {
            type Value = CategoryMask;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("an array of SponsorBlock categories")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut mask = CategoryMask::default();
                while let Some(cat) = seq.next_element::<SegmentCategory>()? {
                    mask.insert(cat);
                }
                Ok(mask)
            }
        }

        deserializer.deserialize_seq(MaskVisitor)
    }
}

/// One cached video's segments and which categories were asked for.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SegmentEntry {
    /// Unix epoch seconds when fetched.
    pub fetched: u64,
    pub asked: CategoryMask,
    pub segments: Vec<SkipSegment>,
}

/// Disk cache (`segments.json`): 7-day TTL for streamed videos, permanent for downloads.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct SegmentMemory {
    #[serde(default)]
    pub entries: HashMap<String, SegmentEntry>,
}

impl SegmentMemory {
    pub fn path() -> PathBuf {
        crate::settings::data_dir().join("segments.json")
    }

    pub fn load() -> Self {
        Self::load_from(&Self::path())
    }

    pub fn load_from(path: &Path) -> Self {
        crate::settings::read_json_within(path, MAX_CACHE_BYTES).unwrap_or_default()
    }

    /// Saves in ticket order so an older background write can't overwrite a newer one.
    pub fn save(&self, ticket: u64) -> bool {
        crate::settings::SEGMENTS_SAVES.save_with(ticket, || {
            let written = crate::settings::try_write_json_gz(&Self::path(), self);
            if let Err(e) = &written {
                log::warn!("could not save SponsorBlock segments: {e}");
            }
            written.is_ok()
        })
    }

    #[cfg(test)]
    pub fn save_to(&self, path: &Path) -> bool {
        let written = crate::settings::try_write_json_gz(path, self);
        if let Err(e) = &written {
            log::warn!("could not save SponsorBlock segments: {e}");
        }
        written.is_ok()
    }

    pub fn get(&self, id: &str) -> Option<&SegmentEntry> {
        self.entries.get(id)
    }

    fn is_stale(entry: &SegmentEntry, now: u64) -> bool {
        // A clock put backwards counts as stale, just like an expired entry.
        now < entry.fetched || now - entry.fetched >= FRESH_FOR_SECS
    }

    /// Categories from `wanted` not covered by a fresh cached entry for `id`.
    pub fn missing(
        &self,
        id: &str,
        wanted: &HashSet<SegmentCategory>,
        downloaded: bool,
        now: u64,
    ) -> HashSet<SegmentCategory> {
        let Some(entry) = self.entries.get(id) else {
            return wanted.clone();
        };
        if !downloaded && Self::is_stale(entry, now) {
            return wanted.clone();
        }
        wanted
            .iter()
            .copied()
            .filter(|&c| !entry.asked.contains(c))
            .collect()
    }

    /// True if missing, short of any wanted category, or past the 7-day TTL.
    #[cfg(test)]
    pub fn needs(
        &self,
        id: &str,
        wanted: &HashSet<SegmentCategory>,
        downloaded: bool,
        now: u64,
    ) -> bool {
        !self.missing(id, wanted, downloaded, now).is_empty()
    }

    /// Merges newly fetched categories into a fresh entry (or replaces a stale or
    /// missing one), preserving untouched categories and the earlier fetch time.
    pub fn merge(
        &mut self,
        id: String,
        fetched_cats: HashSet<SegmentCategory>,
        mut new_segments: Vec<SkipSegment>,
        downloaded: bool,
        now: u64,
        is_downloaded: impl Fn(&str) -> bool,
    ) {
        let fetched_mask = CategoryMask::from_set(&fetched_cats);
        let entry = match self.entries.get(&id) {
            Some(old) if downloaded || !Self::is_stale(old, now) => {
                let mut segments: Vec<SkipSegment> = old
                    .segments
                    .iter()
                    .filter(|s| !fetched_mask.contains(s.category))
                    .cloned()
                    .collect();
                segments.extend(new_segments);
                segments.sort_by(|a, b| a.start.total_cmp(&b.start));
                SegmentEntry {
                    fetched: old.fetched.min(now),
                    asked: old.asked.union(fetched_mask),
                    segments,
                }
            }
            _ => {
                new_segments.sort_by(|a, b| a.start.total_cmp(&b.start));
                SegmentEntry {
                    fetched: now,
                    asked: fetched_mask,
                    segments: new_segments,
                }
            }
        };
        self.keep(id, entry, is_downloaded);
    }

    /// Stores `entry` and drops the oldest non-downloaded entries past `CACHE_LIMIT`.
    pub fn keep(&mut self, id: String, entry: SegmentEntry, is_downloaded: impl Fn(&str) -> bool) {
        self.entries.insert(id, entry);
        if self.entries.len() <= CACHE_LIMIT {
            return;
        }
        let mut spare = 0usize;
        let mut oldest: Option<(&str, u64)> = None;
        for (key, value) in &self.entries {
            if is_downloaded(key) {
                continue;
            }
            spare += 1;
            if oldest.is_none_or(|(_, t)| value.fetched < t) {
                oldest = Some((key.as_str(), value.fetched));
            }
        }
        if spare <= CACHE_LIMIT {
            return;
        }
        if spare == CACHE_LIMIT + 1 {
            if let Some((key, _)) = oldest {
                let key = key.to_owned();
                self.entries.remove(&key);
            }
            return;
        }
        let drop_count = spare - CACHE_LIMIT;
        let mut candidates: Vec<(u64, String)> = self
            .entries
            .iter()
            .filter(|(key, _)| !is_downloaded(key))
            .map(|(key, value)| (value.fetched, key.clone()))
            .collect();
        if drop_count < candidates.len() {
            candidates.select_nth_unstable_by_key(drop_count, |&(fetched, _)| fetched);
            candidates.truncate(drop_count);
        }
        for (_, key) in candidates {
            self.entries.remove(&key);
        }
    }

    pub fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANSWER: &str = r#"[
      {"videoID": "other", "segments": [{"segment": [1, 2], "category": "music_offtopic", "actionType": "skip"}]},
      {"videoID": "abc", "segments": [
        {"segment": [40, 50], "category": "music_offtopic", "actionType": "skip", "videoDuration": 200},
        {"segment": [0, 12.5], "category": "music_offtopic", "actionType": "skip", "videoDuration": 0},
        {"segment": [45, 60], "category": "sponsor", "actionType": "skip"},
        {"segment": [70, 80], "category": "music_offtopic", "actionType": "mute"},
        {"segment": [90, 95], "category": "filler", "actionType": "skip"},
        {"segment": [99, 99], "category": "intro", "actionType": "skip"},
        {"segment": [-1, 3], "category": "intro", "actionType": "skip"}
      ]}
    ]"#;

    #[test]
    fn hash_prefix_produces_exact_5_hex_chars() {
        // SHA-256("dQw4w9WgXcQ") starts with "5f6b0b4e..."
        let prefix = hash_prefix("dQw4w9WgXcQ");
        assert_eq!(PREFIX_LEN, 5);
        assert_eq!(prefix.len(), 5);
        assert_eq!(prefix, "5f6b0");
        assert!(
            prefix
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        let cats = HashSet::from([SegmentCategory::Sponsor, SegmentCategory::MusicOfftopic]);
        let url = request_url("dQw4w9WgXcQ", &cats).unwrap();
        assert_eq!(url.host_str(), Some(HOST));
        assert!(!url.as_str().contains("dQw4w9WgXcQ"));
        assert_eq!(url.path(), format!("/api/skipSegments/{prefix}"));
        assert_eq!(
            url.query(),
            Some("category=music_offtopic&category=sponsor&actionType=skip")
        );
        assert!(request_url("dQw4w9WgXcQ", &HashSet::new()).is_none());
        assert!(request_url("", &cats).is_none());
    }

    #[test]
    fn parses_skips_in_order_and_joins_overlaps() {
        let found = parse_segments(ANSWER.as_bytes(), "abc").unwrap();
        assert_eq!(
            found,
            [
                SkipSegment {
                    category: SegmentCategory::MusicOfftopic,
                    start: 0.0,
                    end: 12.5,
                    length: None,
                },
                SkipSegment {
                    category: SegmentCategory::MusicOfftopic,
                    start: 40.0,
                    end: 50.0,
                    length: Some(200.0),
                },
                SkipSegment {
                    category: SegmentCategory::Sponsor,
                    start: 45.0,
                    end: 60.0,
                    length: None,
                },
            ]
        );
        assert_eq!(
            joined(&found),
            [
                SkipSegment {
                    category: SegmentCategory::MusicOfftopic,
                    start: 0.0,
                    end: 12.5,
                    length: None,
                },
                SkipSegment {
                    category: SegmentCategory::MusicOfftopic,
                    start: 40.0,
                    end: 60.0,
                    length: Some(200.0),
                },
            ]
        );
        assert!(
            parse_segments(ANSWER.as_bytes(), "missing")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn ignores_malformed_and_null_sibling_videos_in_bucket() {
        let bucket = br#"[
          {"videoID": "null_sib", "segments": null},
          {"videoID": "bad_type", "segments": "not an array"},
          {"videoID": "bad_seg", "segments": [{"segment": "oops", "category": 123}]},
          {"videoID": null, "segments": [1, 2, 3]},
          {"videoID": "target", "segments": [
            {"segment": [10, 20], "category": "intro", "actionType": "skip"}
          ]}
        ]"#;
        let found = parse_segments(bucket, "target").unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].start, found[0].end), (10.0, 20.0));
        assert_eq!(found[0].category, SegmentCategory::Intro);

        assert!(parse_segments(bucket, "null_sib").unwrap().is_empty());
    }

    #[test]
    fn joined_handles_unsorted_segments() {
        let seg = |category, start, end| SkipSegment {
            category,
            start,
            end,
            length: None,
        };
        let disjoint = joined(&[
            seg(SegmentCategory::Outro, 40.0, 50.0),
            seg(SegmentCategory::Intro, 10.0, 20.0),
        ]);
        assert_eq!(
            disjoint,
            [
                seg(SegmentCategory::Intro, 10.0, 20.0),
                seg(SegmentCategory::Outro, 40.0, 50.0),
            ]
        );

        let overlapping = joined(&[
            seg(SegmentCategory::Sponsor, 45.0, 60.0),
            seg(SegmentCategory::MusicOfftopic, 40.0, 50.0),
        ]);
        assert_eq!(
            overlapping,
            [seg(SegmentCategory::MusicOfftopic, 40.0, 60.0)]
        );
    }

    #[test]
    fn active_segments_filters_by_category_and_duration_slack() {
        let found = parse_segments(ANSWER.as_bytes(), "abc").unwrap();
        let cats = HashSet::from([SegmentCategory::MusicOfftopic, SegmentCategory::Sponsor]);
        // Duration 201.5 is within 2s of 200 -> keeps all and merges 40..50 + 45..60.
        let near = active_segments(&found, &cats, 201.5);
        assert_eq!(near.len(), 2);
        assert_eq!((near[1].start, near[1].end), (40.0, 60.0));
        // Duration 210 is outside 2s of 200 -> drops the 40..50 segment, keeps 45..60.
        let far = active_segments(&found, &cats, 210.0);
        assert_eq!(far.len(), 2);
        assert_eq!((far[1].start, far[1].end), (45.0, 60.0));
        assert_eq!(far[1].category, SegmentCategory::Sponsor);
    }

    #[test]
    fn applies_music_offtopic_only_to_videos_and_rest_only_to_episodes() {
        let all: HashSet<_> = SegmentCategory::ALL.into_iter().collect();
        assert_eq!(
            SegmentCategory::defaults(),
            HashSet::from([SegmentCategory::MusicOfftopic])
        );
        let song = Track {
            id: "abcdefghijk".into(),
            ..Default::default()
        };
        assert!(SegmentCategory::applicable(&song, &all).is_empty());

        let video = Track {
            id: "abcdefghijk".into(),
            video: true,
            ..Default::default()
        };
        assert_eq!(
            SegmentCategory::applicable(&video, &all),
            HashSet::from([SegmentCategory::MusicOfftopic])
        );

        let episode = Track {
            id: "abcdefghijk".into(),
            episode: Some(Box::new(crate::api::Episode {
                date: String::new(),
                show: None,
                published: None,
            })),
            ..Default::default()
        };
        let ep_cats = SegmentCategory::applicable(&episode, &all);
        assert!(!ep_cats.contains(&SegmentCategory::MusicOfftopic));
        assert_eq!(ep_cats.len(), 5);

        let upload = Track {
            video: true,
            upload: true,
            ..video.clone()
        };
        assert!(SegmentCategory::applicable(&upload, &all).is_empty());

        let local = Track {
            id: r"C:\Music\a.flac".into(),
            video: true,
            ..video
        };
        assert!(local.is_local());
        assert!(SegmentCategory::applicable(&local, &all).is_empty());

        for cat in SegmentCategory::ALL {
            let json = serde_json::to_string(&cat).unwrap();
            assert_eq!(json, format!("\"{}\"", cat.api_name()));
            assert_eq!(serde_json::from_str::<SegmentCategory>(&json).unwrap(), cat);
        }
    }

    #[test]
    fn memory_enforces_ttl_downloads_eviction_and_disk_round_trip() {
        let mut mem = SegmentMemory::default();
        let wanted = HashSet::from([SegmentCategory::MusicOfftopic]);
        let entry = |fetched: u64| SegmentEntry {
            fetched,
            asked: CategoryMask::from_set(&wanted),
            segments: vec![SkipSegment {
                category: SegmentCategory::MusicOfftopic,
                start: 1.0,
                end: 5.0,
                length: None,
            }],
        };
        assert!(mem.needs("v1", &wanted, false, 1000));
        mem.keep("v1".into(), entry(1000), |_| false);
        assert!(!mem.needs("v1", &wanted, false, 1000 + FRESH_FOR_SECS - 1));
        assert!(mem.needs("v1", &wanted, false, 1000 + FRESH_FOR_SECS));
        assert!(mem.needs("v1", &wanted, false, 999), "clock put back");
        assert!(
            !mem.needs("v1", &wanted, true, 1000 + FRESH_FOR_SECS * 10),
            "downloaded stays forever"
        );
        let more = HashSet::from([SegmentCategory::MusicOfftopic, SegmentCategory::Intro]);
        assert!(
            mem.needs("v1", &more, true, 1000),
            "new category asks again"
        );

        // Single eviction past CACHE_LIMIT spares downloaded entries and drops the oldest spare.
        let mut cap = SegmentMemory::default();
        cap.keep("dl".into(), entry(1), |id| id == "dl");
        for i in 0..=CACHE_LIMIT {
            cap.keep(format!("v{i}"), entry(10 + i as u64), |id| id == "dl");
        }
        assert!(cap.get("dl").is_some(), "download spared");
        assert!(cap.get("v0").is_none(), "oldest non-downloaded evicted");
        assert!(cap.get(&format!("v{CACHE_LIMIT}")).is_some());
        assert_eq!(cap.entries.len(), CACHE_LIMIT + 1);

        // Bulk eviction drops all oldest non-downloaded entries in one pass.
        let mut bulk = SegmentMemory::default();
        bulk.keep("keep_dl".into(), entry(1), |_| true);
        for i in 0..(CACHE_LIMIT + 19) {
            bulk.keep(format!("b{i}"), entry(100 + i as u64), |_| true);
        }
        bulk.keep(
            format!("b{}", CACHE_LIMIT + 19),
            entry(100 + (CACHE_LIMIT + 19) as u64),
            |id| id == "keep_dl",
        );
        assert!(bulk.get("keep_dl").is_some(), "download spared in bulk");
        assert_eq!(bulk.entries.len(), CACHE_LIMIT + 1);
        for i in 0..20 {
            assert!(bulk.get(&format!("b{i}")).is_none(), "b{i} evicted");
        }
        for i in 20..(CACHE_LIMIT + 20) {
            assert!(bulk.get(&format!("b{i}")).is_some(), "b{i} kept");
        }

        let path = std::env::temp_dir().join(format!("lily-sb-{}.json", std::process::id()));
        assert!(mem.save_to(&path));
        let loaded = SegmentMemory::load_from(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(loaded.get("v1"), mem.get("v1"));
    }

    #[test]
    fn missing_and_merge_fetch_only_delta_categories_and_preserve_expiry() {
        let mut mem = SegmentMemory::default();
        let seg = |category, start, end| SkipSegment {
            category,
            start,
            end,
            length: None,
        };
        let sponsor = HashSet::from([SegmentCategory::Sponsor]);
        let both = HashSet::from([SegmentCategory::Sponsor, SegmentCategory::Intro]);

        assert_eq!(mem.missing("ep1", &sponsor, false, 1_000), sponsor);
        mem.merge(
            "ep1".into(),
            sponsor.clone(),
            vec![seg(SegmentCategory::Sponsor, 30.0, 40.0)],
            false,
            1_000,
            |_| false,
        );

        // Enabling Intro later only asks for Intro, not Sponsor again.
        assert_eq!(
            mem.missing("ep1", &both, false, 1_500),
            HashSet::from([SegmentCategory::Intro])
        );
        mem.merge(
            "ep1".into(),
            HashSet::from([SegmentCategory::Intro]),
            vec![seg(SegmentCategory::Intro, 5.0, 12.0)],
            false,
            1_500,
            |_| false,
        );
        let entry = mem.get("ep1").unwrap();
        assert_eq!(entry.fetched, 1_000, "preserves earlier category expiry");
        assert_eq!(entry.asked, CategoryMask::from_set(&both));
        assert_eq!(
            entry.segments,
            vec![
                seg(SegmentCategory::Intro, 5.0, 12.0),
                seg(SegmentCategory::Sponsor, 30.0, 40.0),
            ]
        );
        assert!(mem.missing("ep1", &both, false, 1_500).is_empty());

        // Re-merging an already-asked category replaces its old segments without duplicates.
        mem.merge(
            "ep1".into(),
            sponsor.clone(),
            vec![seg(SegmentCategory::Sponsor, 35.0, 45.0)],
            false,
            1_600,
            |_| false,
        );
        assert_eq!(
            mem.get("ep1").unwrap().segments,
            vec![
                seg(SegmentCategory::Intro, 5.0, 12.0),
                seg(SegmentCategory::Sponsor, 35.0, 45.0),
            ]
        );

        // Once expired (for streamed entries), missing asks all wanted and merge replaces whole.
        let expired = 1_000 + FRESH_FOR_SECS;
        assert_eq!(mem.missing("ep1", &both, false, expired), both);
        // Downloaded entries never expire, so only unasked categories are missing.
        let with_outro = HashSet::from([
            SegmentCategory::Sponsor,
            SegmentCategory::Intro,
            SegmentCategory::Outro,
        ]);
        assert_eq!(
            mem.missing("ep1", &with_outro, true, expired),
            HashSet::from([SegmentCategory::Outro])
        );

        mem.merge(
            "ep1".into(),
            sponsor.clone(),
            vec![seg(SegmentCategory::Sponsor, 50.0, 60.0)],
            false,
            expired,
            |_| false,
        );
        let replaced = mem.get("ep1").unwrap();
        assert_eq!(replaced.fetched, expired);
        assert_eq!(replaced.asked, CategoryMask::from_set(&sponsor));
        assert_eq!(
            replaced.segments,
            vec![seg(SegmentCategory::Sponsor, 50.0, 60.0)]
        );
    }

    #[test]
    fn category_mask_is_one_byte_and_keeps_json_array_format() {
        assert_eq!(std::mem::size_of::<CategoryMask>(), 1);
        let set = HashSet::from([SegmentCategory::Sponsor, SegmentCategory::MusicOfftopic]);
        let mask = CategoryMask::from_set(&set);
        let json = serde_json::to_string(&mask).unwrap();
        assert_eq!(json, r#"["music_offtopic","sponsor"]"#);
        let parsed: CategoryMask = serde_json::from_str(r#"["sponsor","music_offtopic"]"#).unwrap();
        assert_eq!(parsed, mask);
    }
}
