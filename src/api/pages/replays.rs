//! YouTube's most replayed heat map: how often each stretch of a song is
//! played again. From YouTube's website, as YouTube Music's answers have none.

use std::borrow::Cow;

use serde::Deserialize;
use serde_json::{json, value::RawValue};

use crate::api::{
    Result, err,
    innertube::{Query, WEB, masks},
    parse::each,
    video_id,
};

/// Points across the song.
const POINTS: usize = 100;
/// Every play starts at the intro, so it always leads: the best part is
/// sought past 10 s or 5% of the song.
const INTRO_SECS: f64 = 10.0;
const INTRO_SHARE: f64 = 0.05;
/// How far above the dip before it the best part must rise, on YouTube's
/// scale of 0 to 1.
const RISE: f64 = 0.1;

#[derive(Debug, Clone, PartialEq)]
pub struct Replays {
    /// `POINTS` of them, evenly spaced over the song, each from 0 to 1.
    pub heat: Vec<f32>,
    /// Where the most replayed stretch past the intro starts, as a fraction
    /// of the song; none where nothing past it stands out.
    pub best: Option<f32>,
}

/// A named chapter in an episode or video, running until the next chapter's start.
#[derive(Debug, Clone, PartialEq)]
pub struct Chapter {
    pub title: String,
    pub start: f64,
}

/// The heat map and chapters from one masked `WEB` `next` request.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Markers {
    pub replays: Option<Replays>,
    /// Strictly ordered; empty unless YouTube gives at least two valid chapters.
    pub chapters: Vec<Chapter>,
}

/// Index of the chapter playing at `time` seconds, or none before the first.
pub fn chapter_at(chapters: &[Chapter], time: f64) -> Option<usize> {
    chapters.iter().rposition(|c| c.start <= time)
}

async fn fetch(q: &Query, id: &str, include_chapters: bool) -> Result<String> {
    let body = json!({ "videoId": video_id(id)? });
    let q = q
        .clone()
        .without_visitor()
        .field_mask(masks::replays_markers(include_chapters))
        .no_retries();
    q.post_as(WEB, "next", body).await.map_err(err)
}

/// Fetches replays and optionally chapters; unretried as it's asked again when shown.
pub(super) async fn markers(q: &Query, id: &str, include_chapters: bool) -> Result<Markers> {
    Ok(read_markers(&fetch(q, id, include_chapters).await?))
}

/// Protobuf's JSON sends 64-bit millisecond fields as strings or numbers.
fn deserialize_millis<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<f64>, D::Error> {
    struct MillisVisitor;

    impl serde::de::Visitor<'_> for MillisVisitor {
        type Value = Option<f64>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("milliseconds as number or string")
        }

        fn visit_f64<E>(self, v: f64) -> std::result::Result<Self::Value, E> {
            Ok(Some(v))
        }

        fn visit_i64<E>(self, v: i64) -> std::result::Result<Self::Value, E> {
            Ok(Some(v as f64))
        }

        fn visit_u64<E>(self, v: u64) -> std::result::Result<Self::Value, E> {
            Ok(Some(v as f64))
        }

        fn visit_str<E>(self, v: &str) -> std::result::Result<Self::Value, E> {
            Ok(v.parse().ok())
        }

        fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }

        fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
            Ok(None)
        }
    }

    deserializer.deserialize_any(MillisVisitor)
}

/// A `null` reads as absent, so one odd field doesn't fail the whole answer.
fn or_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::deserialize(deserializer)?.unwrap_or_default())
}

// Lists stay raw and are read item by item, so one odd item is skipped alone.
#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct MarkersResponse {
    #[serde(deserialize_with = "or_default")]
    framework_updates: FrameworkUpdates,
    #[serde(deserialize_with = "or_default")]
    player_overlays: PlayerOverlays,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct FrameworkUpdates {
    #[serde(deserialize_with = "or_default")]
    entity_batch_update: EntityBatchUpdate,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct EntityBatchUpdate {
    #[serde(deserialize_with = "or_default")]
    mutations: Vec<Box<RawValue>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Mutation<'a> {
    #[serde(borrow)]
    payload: Option<MutationPayload<'a>>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct MutationPayload<'a> {
    #[serde(borrow)]
    macro_markers_list_entity: Option<MacroMarkersEntity<'a>>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct MacroMarkersEntity<'a> {
    #[serde(borrow)]
    markers_list: Option<MarkersList<'a>>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct MarkersList<'a> {
    #[serde(borrow)]
    marker_type: Cow<'a, str>,
    markers: Vec<Box<RawValue>>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct RawMarker {
    #[serde(deserialize_with = "deserialize_millis")]
    start_millis: Option<f64>,
    #[serde(deserialize_with = "deserialize_millis")]
    duration_millis: Option<f64>,
    intensity_score_normalized: Option<f64>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct PlayerOverlays {
    #[serde(deserialize_with = "or_default")]
    player_overlay_renderer: PlayerOverlayRenderer,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct PlayerOverlayRenderer {
    #[serde(deserialize_with = "or_default")]
    decorated_player_bar_renderer: DecoratedPlayerBarOuter,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct DecoratedPlayerBarOuter {
    #[serde(deserialize_with = "or_default")]
    decorated_player_bar_renderer: DecoratedPlayerBarInner,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct DecoratedPlayerBarInner {
    #[serde(deserialize_with = "or_default")]
    player_bar: PlayerBar,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct PlayerBar {
    #[serde(deserialize_with = "or_default")]
    multi_markers_player_bar_renderer: MultiMarkersPlayerBar,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct MultiMarkersPlayerBar {
    #[serde(deserialize_with = "or_default")]
    markers_map: Vec<Box<RawValue>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MarkersMapEntry<'a> {
    #[serde(borrow)]
    key: Cow<'a, str>,
    value: MarkersMapValue,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct MarkersMapValue {
    chapters: Vec<Box<RawValue>>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ChapterItem<'a> {
    #[serde(borrow)]
    chapter_renderer: Option<RawChapter<'a>>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct RawChapter<'a> {
    #[serde(borrow)]
    title: ChapterTitle<'a>,
    #[serde(deserialize_with = "deserialize_millis")]
    time_range_start_millis: Option<f64>,
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
struct ChapterTitle<'a> {
    #[serde(borrow)]
    simple_text: Option<Cow<'a, str>>,
    #[serde(borrow)]
    runs: Vec<TextRun<'a>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TextRun<'a> {
    #[serde(borrow)]
    text: Cow<'a, str>,
}

/// A marker's start and end in seconds, and its intensity.
fn marker(m: RawMarker) -> Option<(f64, f64, f64)> {
    let start = m.start_millis? / 1000.0;
    let end = start + m.duration_millis? / 1000.0;
    let value = m.intensity_score_normalized?;
    (end > start && end.is_finite() && value.is_finite())
        .then(|| (start, end, value.clamp(0.0, 1.0)))
}

fn read_markers(json: &str) -> Markers {
    let Ok(answer) = serde_json::from_str::<MarkersResponse>(json) else {
        return Markers::default();
    };
    Markers {
        replays: read_replays(&answer),
        chapters: read_chapters(&answer),
    }
}

fn read_chapters(answer: &MarkersResponse) -> Vec<Chapter> {
    let maps: Vec<MarkersMapEntry<'_>> = each(
        &answer
            .player_overlays
            .player_overlay_renderer
            .decorated_player_bar_renderer
            .decorated_player_bar_renderer
            .player_bar
            .multi_markers_player_bar_renderer
            .markers_map,
    )
    .collect();
    // Uploader chapters beat YouTube's auto-generated ones.
    let map = maps
        .iter()
        .find(|m| m.key == "DESCRIPTION_CHAPTERS")
        .or_else(|| maps.iter().find(|m| m.key == "AUTO_CHAPTERS"));
    let Some(map) = map else {
        return Vec::new();
    };
    let chapters: Vec<Chapter> = each(&map.value.chapters)
        .filter_map(|item: ChapterItem<'_>| {
            let chapter = item.chapter_renderer?;
            let title = chapter_title(&chapter.title)?;
            let ms = chapter.time_range_start_millis?;
            if !(0.0..i64::MAX as f64).contains(&ms) {
                return None;
            }
            Some(Chapter {
                title,
                start: ms / 1000.0,
            })
        })
        .collect();
    let ordered = chapters.windows(2).all(|w| w[1].start > w[0].start);
    if chapters.len() > 1 && ordered {
        chapters
    } else {
        Vec::new()
    }
}

fn chapter_title(title: &ChapterTitle<'_>) -> Option<String> {
    if let Some(simple) = title.simple_text.as_deref() {
        let trimmed = simple.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if title.runs.is_empty() {
        return None;
    }
    let cap = title.runs.iter().map(|r| r.text.len()).sum();
    let mut raw = String::with_capacity(cap);
    for run in &title.runs {
        raw.push_str(&run.text);
    }
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[cfg(test)]
fn read(json: &str) -> Option<Replays> {
    let answer = serde_json::from_str::<MarkersResponse>(json).ok()?;
    read_replays(&answer)
}

fn read_replays(answer: &MarkersResponse) -> Option<Replays> {
    let mutations = &answer.framework_updates.entity_batch_update.mutations;
    let list = each(mutations)
        .filter_map(|m: Mutation<'_>| m.payload?.macro_markers_list_entity?.markers_list)
        .find(|l| l.marker_type == "MARKER_TYPE_HEATMAP")?;
    let markers: Vec<_> = each(&list.markers).filter_map(marker).collect();
    let total = markers.last().map(|m| m.1).filter(|&end| end > 0.0)?;

    let mut at = 0;
    let heat = (0..POINTS)
        .map(|point| {
            let time = (point as f64 + 0.5) * total / POINTS as f64;
            while at < markers.len() - 1 && markers[at].1 <= time {
                at += 1;
            }
            markers[at].2 as f32
        })
        .collect();

    // Measured from the dip before it, so a curve that only falls from the
    // intro, or stays flat, has none.
    let skip = INTRO_SECS.max(total * INTRO_SHARE);
    let mut lowest = f64::INFINITY;
    let mut best: Option<(f64, f64)> = None;
    for &(start, _, value) in markers.iter().filter(|m| m.0 >= skip) {
        lowest = lowest.min(value);
        if value - lowest >= RISE && best.is_none_or(|(_, top)| value > top) {
            best = Some((start, value));
        }
    }
    Some(Replays {
        heat,
        best: best.map(|(start, _)| (start / total) as f32),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An answer as the mask leaves it: a deletion, then the heat map of
    /// `markers` in seconds, sent in milliseconds as YouTube does.
    fn answer(markers: &[(u32, u32, f64)]) -> String {
        let list: Vec<String> = (markers.iter())
            .map(|(start, length, value)| {
                format!(
                    r#"{{"startMillis":"{}","durationMillis":"{}","intensityScoreNormalized":{value}}}"#,
                    start * 1000,
                    length * 1000
                )
            })
            .collect();
        format!(
            r#"{{"frameworkUpdates":{{"entityBatchUpdate":{{"mutations":[
              {{"entityKey":"a","type":"ENTITY_MUTATION_TYPE_DELETE"}},
              {{"payload":{{"macroMarkersListEntity":{{"markersList":{{"markerType":"MARKER_TYPE_HEATMAP","markers":[{}]}}}}}}}}
            ]}}}}}}"#,
            list.join(",")
        )
    }

    #[test]
    fn resamples_and_finds_the_best_part_after_the_intro() {
        let marks = [
            (0, 40, 1.0),
            (40, 40, 0.3),
            (80, 40, 0.9),
            (120, 40, 0.5),
            (160, 40, 0.2),
        ];
        let replays = read(&answer(&marks)).unwrap();
        assert_eq!(replays.heat.len(), POINTS);
        assert_eq!(replays.heat[0], 1.0);
        assert_eq!(replays.heat[20], 0.3, "the point from 40 s to 42 s");
        assert_eq!(replays.heat[99], 0.2);
        assert_eq!(
            replays.best,
            Some(0.4),
            "the intro, though higher, is passed over"
        );
    }

    #[test]
    fn a_curve_that_only_falls_has_no_best_part() {
        let falling = read(&answer(&[(0, 100, 1.0), (100, 100, 0.5)])).unwrap();
        assert_eq!(falling.best, None);
        let intro = read(&answer(&[(0, 5, 0.2), (5, 5, 1.0), (10, 190, 0.1)])).unwrap();
        assert_eq!(
            intro.best, None,
            "a rise within the first 10 s is still the intro"
        );
        let uptick = [(0, 10, 1.0), (10, 10, 0.4), (20, 10, 0.45), (30, 170, 0.3)];
        let uptick = read(&answer(&uptick)).unwrap();
        assert_eq!(uptick.best, None, "too small a rise to stand out");
    }

    #[test]
    fn songs_with_few_plays_have_none() {
        assert_eq!(read("{}"), None);
        let empty =
            r#"{"frameworkUpdates":{"entityBatchUpdate":{"mutations":[{},{"payload":{}}]}}}"#;
        assert_eq!(
            read(empty),
            None,
            "as YouTube answers them through the mask"
        );
        assert_eq!(read(&answer(&[])), None);
        assert_eq!(read("not json"), None);
    }

    #[test]
    fn skips_an_odd_marker_and_reads_null_as_absent() {
        let marks = [(0, 40, 1.0), (40, 40, 0.3), (80, 40, 0.9)];
        let odd = answer(&marks)
            .replacen('{', r#"{"playerOverlays":null,"#, 1)
            .replace(
                r#""markers":["#,
                r#""markers":[{"startMillis":"0","durationMillis":"1","intensityScoreNormalized":"high"},"#,
            );
        let plain = read(&answer(&marks));
        assert!(plain.is_some());
        assert_eq!(read_markers(&odd).replays, plain);
    }

    #[test]
    fn reads_chapters_preferring_description_over_auto() {
        let mk_chap = |title: &str, ms: u64| json!({"chapterRenderer": {"title": {"simpleText": title}, "timeRangeStartMillis": ms}});
        let payload = json!({
            "playerOverlays": {"playerOverlayRenderer": {"decoratedPlayerBarRenderer": {"decoratedPlayerBarRenderer": {
                "playerBar": {"multiMarkersPlayerBarRenderer": {"markersMap": [
                    {"key": "AUTO_CHAPTERS", "value": {"chapters": [mk_chap("Auto 1", 0), mk_chap("Auto 2", 30_000)]}},
                    {"key": "DESCRIPTION_CHAPTERS", "value": {"chapters": [mk_chap("Intro", 0), mk_chap("Topic A", 60_000), mk_chap("Outro", 180_000)]}}
                ]}}
            }}}}
        });
        let markers = read_markers(&payload.to_string());
        assert!(markers.replays.is_none());
        assert_eq!(
            markers.chapters,
            [
                Chapter {
                    title: "Intro".into(),
                    start: 0.0
                },
                Chapter {
                    title: "Topic A".into(),
                    start: 60.0
                },
                Chapter {
                    title: "Outro".into(),
                    start: 180.0
                },
            ]
        );
        assert_eq!(chapter_at(&markers.chapters, 0.0), Some(0));
        assert_eq!(chapter_at(&markers.chapters, 65.0), Some(1));
        assert_eq!(chapter_at(&markers.chapters, 200.0), Some(2));
        assert_eq!(chapter_at(&markers.chapters, -1.0), None);

        // Single or out-of-order chapters are discarded.
        let bad = json!({
            "playerOverlays": {"playerOverlayRenderer": {"decoratedPlayerBarRenderer": {"decoratedPlayerBarRenderer": {
                "playerBar": {"multiMarkersPlayerBarRenderer": {"markersMap": [
                    {"key": "AUTO_CHAPTERS", "value": {"chapters": [mk_chap("Late", 60_000), mk_chap("Early", 10_000)]}}
                ]}}
            }}}}
        });
        assert!(read_markers(&bad.to_string()).chapters.is_empty());
    }

    #[test]
    fn heatmap_mask_omits_chapters_when_not_requested() {
        let plain = masks::replays_markers(false);
        let with_chapters = masks::replays_markers(true);
        assert!(plain.contains("macroMarkersListEntity.markersList("));
        assert!(!plain.contains("multiMarkersPlayerBarRenderer"));
        assert!(with_chapters.starts_with(plain));
        assert!(
            with_chapters
                .contains("chapterRenderer(title(simpleText,runs.text),timeRangeStartMillis)")
        );
    }
}
