// YouTube's timedtext captions used as a last-resort lyrics fallback

use std::{borrow::Cow, time::Duration};

use serde::Deserialize;

use super::{Lyrics, Source, formats, sites};

pub(super) const CAPTIONS: &str = Source::Captions.label();
const TIMEOUT: Duration = Duration::from_secs(6);
// a start past a day can't be a song's timing
const MAX_START_MS: f64 = 86_400_000.0;

#[derive(Deserialize)]
struct Player<'a> {
    #[serde(borrow)]
    captions: Option<CaptionsBlock<'a>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CaptionsBlock<'a> {
    #[serde(borrow)]
    player_captions_tracklist_renderer: Option<TracklistRenderer<'a>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TracklistRenderer<'a> {
    #[serde(borrow)]
    caption_tracks: Option<Vec<CaptionTrack<'a>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CaptionTrack<'a> {
    #[serde(borrow)]
    base_url: Option<Cow<'a, str>>,
    #[serde(borrow)]
    language_code: Option<Cow<'a, str>>,
    #[serde(borrow)]
    kind: Option<Cow<'a, str>>,
}

impl CaptionTrack<'_> {
    fn is_asr(&self) -> bool {
        self.kind.as_deref() == Some("asr")
    }

    fn language(&self) -> Option<&str> {
        let code = self.language_code.as_deref()?;
        Some(crate::i18n::base_language(code)).filter(|lang| !lang.is_empty())
    }
}

#[derive(Deserialize)]
struct TimedText<'a> {
    #[serde(borrow)]
    events: Option<Vec<Event<'a>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Event<'a> {
    t_start_ms: Option<f64>,
    #[serde(borrow)]
    segs: Option<Vec<Segment<'a>>>,
}

#[derive(Deserialize)]
struct Segment<'a> {
    #[serde(borrow)]
    utf8: Option<Cow<'a, str>>,
}

// `None` when asking failed, `Some(None)` when the video has no usable captions
pub(crate) async fn fetch(api: &crate::api::Api, video_id: &str) -> Option<Option<Lyrics>> {
    if !crate::api::is_video_id(video_id) {
        return Some(None);
    }
    tokio::time::timeout(TIMEOUT, async {
        let visitor = api
            .visitor_data(false)
            .await
            .map_err(|e| log::debug!("captions visitor: {e}"))
            .ok()?;
        let player_json = crate::streams::caption_tracks_json(video_id, &visitor)
            .await
            .map_err(|e| log::debug!("captions player: {e}"))
            .ok()?;
        let Some(url) = track_url(&player_json, &crate::i18n::preferred_languages()) else {
            return Some(None);
        };
        let response = crate::http::client()
            .get(url)
            .send()
            .await
            .map_err(|e| log::debug!("captions timedtext: {}", e.without_url()))
            .ok()?;
        let body = sites::read(response).await?;
        Some(parse(&body))
    })
    .await
    .ok()
    .flatten()
}

// picks the sung language, then manual over ASR, then the user's languages, then YouTube's order
fn track_url(player_json: &str, languages: &[String]) -> Option<String> {
    let player: Player<'_> = serde_json::from_str(player_json).ok()?;
    let tracks = player
        .captions?
        .player_captions_tracklist_renderer?
        .caption_tracks?;
    // speech recognition hears what's sung, so its language beats any translation
    let sung = tracks
        .iter()
        .find(|track| track.is_asr())
        .or(tracks.first())
        .and_then(CaptionTrack::language);
    // Lower is better: sung language, typed by a person, the user's language, YouTube's order.
    type Rank = (bool, bool, usize, usize);
    let mut best: Option<(Rank, &str)> = None;
    for (index, track) in tracks.iter().enumerate() {
        let Some(base_url) = track.base_url.as_deref() else {
            continue;
        };
        let lang = track.language();
        let other_language = match (lang, sung) {
            (Some(lang), Some(sung)) => !lang.eq_ignore_ascii_case(sung),
            (lang, sung) => lang.is_none() && sung.is_some(),
        };
        let lang_pref = lang
            .and_then(|lang| {
                languages.iter().position(|wanted| {
                    crate::i18n::base_language(wanted).eq_ignore_ascii_case(lang)
                })
            })
            .unwrap_or(languages.len());
        let rank = (other_language, track.is_asr(), lang_pref, index);
        if best
            .as_ref()
            .is_some_and(|(best_rank, _)| rank >= *best_rank)
        {
            continue;
        }
        let before_frag = base_url
            .split_once('#')
            .map_or(base_url, |(before, _)| before);
        if !before_frag.contains('?') || !crate::http::allowed(base_url) {
            continue;
        }
        best = Some((rank, base_url));
    }
    let (_, base_url) = best?;
    let url = crate::http::set_raw_query_param(base_url, "fmt", "json3");
    crate::http::allowed(&url).then_some(url)
}

// parses YouTube's fmt=json3 events into synced lyrics, dropping cues and notes
fn parse(data: &[u8]) -> Option<Lyrics> {
    let timed: TimedText<'_> = serde_json::from_slice(data).ok()?;
    let events = timed.events?;
    let mut timed = Vec::with_capacity(events.len().min(formats::MAX_LINES));
    let mut raw = String::new();
    for event in events {
        let Some(ms) = event
            .t_start_ms
            .filter(|ms| (0.0..=MAX_START_MS).contains(ms))
        else {
            continue;
        };
        let Some(segs) = event.segs else {
            continue;
        };
        raw.clear();
        for utf8 in segs.into_iter().filter_map(|seg| seg.utf8) {
            raw.push_str(&utf8);
        }
        let line = clean_line(&raw);
        if line.is_empty() || is_cue(&line) {
            continue;
        }
        if timed.len() >= formats::MAX_LINES {
            return None;
        }
        timed.push((ms / 1000.0, line.into_owned()));
    }
    if timed.is_empty() {
        return None;
    }
    // stable, so cues sharing a start keep the track's order
    timed.sort_by(|a, b| a.0.total_cmp(&b.0));
    let (starts, lines): (Vec<f64>, Vec<String>) = timed.into_iter().unzip();
    let lyrics = Lyrics {
        lines,
        starts,
        source: CAPTIONS.to_owned(),
        ..Lyrics::default()
    };
    lyrics.within_limits().then_some(lyrics)
}

fn is_not_sung(c: char) -> bool {
    c.is_whitespace() || matches!(c, '♪' | '♫' | '♬' | '🎵' | '🎶')
}

fn is_cue(line: &str) -> bool {
    line.starts_with('[') && line.ends_with(']')
}

// folds line breaks into spaces and trims whitespace and music notes off both ends
fn clean_line(text: &str) -> Cow<'_, str> {
    let text = text.trim_matches(is_not_sung);
    if text.is_empty() {
        return Cow::Borrowed("");
    }
    let mut parts = text.split(['\r', '\n']).filter(|part| !part.is_empty());
    let Some(first) = parts.next() else {
        return Cow::Borrowed("");
    };
    let Some(second) = parts.next() else {
        return Cow::Borrowed(first);
    };
    let mut joined = String::with_capacity(text.len());
    joined.push_str(first);
    joined.push(' ');
    joined.push_str(second);
    for part in parts {
        joined.push(' ');
        joined.push_str(part);
    }
    Cow::Owned(joined)
}

#[cfg(test)]
mod tests {
    use std::fmt::Write;

    use reqwest::Url;

    use super::*;

    // trimmed down from a visionOS player response under the captions field mask
    const PLAYER: &str = r#"{"captions":{"playerCaptionsTracklistRenderer":{"captionTracks":[
      {"baseUrl":"https://www.youtube.com/api/timedtext?v=v1&sparams=ip,ipbits,expire&signature=AB.CD&key=yt8&lang=en","languageCode":"en"},
      {"baseUrl":"https://www.youtube.com/api/timedtext?v=v1&key=yt8&kind=asr&lang=en","languageCode":"en","kind":"asr"},
      {"baseUrl":"https://www.youtube.com/api/timedtext?v=v1&key=yt8&lang=de-DE","languageCode":"de-DE"},
      {"baseUrl":"https://example.com/api/timedtext?v=v1&lang=ja","languageCode":"ja"}
    ]}}}"#;

    fn langs(codes: &[&str]) -> Vec<String> {
        codes.iter().map(|&code| code.to_owned()).collect()
    }

    fn many_events(count: usize, extra_cues: usize) -> Vec<u8> {
        let mut json = String::from(r#"{"events":["#);
        for i in 0..count {
            if i > 0 {
                json.push(',');
            }
            let _ = write!(
                json,
                r#"{{"tStartMs":{},"segs":[{{"utf8":"Line {i}"}}]}}"#,
                i * 1000
            );
        }
        for i in 0..extra_cues {
            if count > 0 || i > 0 {
                json.push(',');
            }
            let _ = write!(
                json,
                r#"{{"tStartMs":{},"segs":[{{"utf8":"[Music]"}}]}}"#,
                (count + i) * 1000
            );
        }
        json.push_str("]}");
        json.into_bytes()
    }

    #[test]
    fn prefers_the_sung_language_then_manual_tracks_then_the_users() {
        // a German user still gets the English the ASR track says is sung, not a translation
        let english = track_url(PLAYER, &langs(&["de-AT", "en-GB"])).expect("sung track");
        assert!(
            english.contains("sparams=ip,ipbits,expire&signature=AB.CD"),
            "signed query must keep its exact encoding"
        );
        assert!(english.ends_with("signature=AB.CD&key=yt8&lang=en&fmt=json3"));

        let parsed = Url::parse(&english).expect("valid URL");
        assert_eq!(parsed.host_str(), Some("www.youtube.com"));

        assert_eq!(track_url("{}", &langs(&["en"])), None);
        assert_eq!(track_url("not json", &langs(&["en"])), None);

        // ASR in the sung language beats a manual translation
        let asr_vs_manual = r#"{"captions":{"playerCaptionsTracklistRenderer":{"captionTracks":[
          {"baseUrl":"https://www.youtube.com/api/timedtext?v=v1&lang=es","languageCode":"es"},
          {"baseUrl":"https://www.youtube.com/api/timedtext?v=v1&kind=asr&lang=en","languageCode":"en","kind":"asr"}
        ]}}}"#;
        assert_eq!(
            track_url(asr_vs_manual, &langs(&["es"])).as_deref(),
            Some("https://www.youtube.com/api/timedtext?v=v1&kind=asr&lang=en&fmt=json3")
        );

        // without ASR the first track is taken as sung, over the user's own language
        let no_asr = r#"{"captions":{"playerCaptionsTracklistRenderer":{"captionTracks":[
          {"baseUrl":"https://www.youtube.com/api/timedtext?v=v1&lang=en-US","languageCode":"en-US"},
          {"baseUrl":"https://www.youtube.com/api/timedtext?v=v1&lang=de","languageCode":"de"},
          {"baseUrl":"https://www.youtube.com/api/timedtext?v=v1&lang=en-GB","languageCode":"en-GB"}
        ]}}}"#;
        assert_eq!(
            track_url(no_asr, &langs(&["de", "en-GB"])).as_deref(),
            Some("https://www.youtube.com/api/timedtext?v=v1&lang=en-US&fmt=json3")
        );

        // missing query, fragment-only query, and plain HTTP must all be refused
        let bad_urls = r#"{"captions":{"playerCaptionsTracklistRenderer":{"captionTracks":[
          {"baseUrl":"https://www.youtube.com/api/timedtext","languageCode":"en"},
          {"baseUrl":"https://www.youtube.com/api/timedtext#frag?v=v1","languageCode":"en"},
          {"baseUrl":"http://www.youtube.com/api/timedtext?v=v1&lang=en","languageCode":"en"}
        ]}}}"#;
        assert_eq!(track_url(bad_urls, &langs(&["en"])), None);

        // an existing fmt param gets swapped for json3 without touching signed params
        let existing_fmt = r#"{"captions":{"playerCaptionsTracklistRenderer":{"captionTracks":[
          {"baseUrl":"https://www.youtube.com/api/timedtext?v=v1&fmt=srv3&sparams=ip,expire&signature=AB.CD","languageCode":"en"}
        ]}}}"#;
        assert_eq!(
            track_url(existing_fmt, &langs(&["en"])).as_deref(),
            Some(
                "https://www.youtube.com/api/timedtext?v=v1&sparams=ip,expire&signature=AB.CD&fmt=json3"
            )
        );
    }

    #[test]
    fn reads_manual_captions_line_by_line() {
        // trimmed down from a manual English track served as fmt=json3
        let manual = r#"{"wireMagic":"pb3","events":[
          {"tStartMs":1360,"dDurationMs":1680,"segs":[{"utf8":"[♪♪♪]"}]},
          {"tStartMs":18640,"dDurationMs":3240,"segs":[{"utf8":"♪ We're no strangers to love ♪"}]},
          {"tStartMs":22640,"dDurationMs":4320,"segs":[{"utf8":"♪ You know the rules\nand so do I ♪"}]}
        ]}"#;
        let lyrics = parse(manual.as_bytes()).expect("manual captions");
        assert_eq!(
            lyrics.lines,
            [
                "We're no strangers to love",
                "You know the rules and so do I"
            ]
        );
        assert_eq!(lyrics.starts, [18.64, 22.64]);
        assert_eq!(lyrics.source, "Source: YouTube captions");
        assert_eq!(Source::of(&lyrics), Some(Source::Captions));
        assert!(lyrics.is_synced());
    }

    #[test]
    fn reads_auto_generated_captions_without_their_breaks_and_cues() {
        // trimmed down from an ASR track with a window event, cues, and bare newlines
        let auto = br#"{"wireMagic":"pb3","events":[
          {"tStartMs":0,"dDurationMs":211879,"id":1,"wpWinPosId":1,"wsWinStyleId":1},
          {"tStartMs":320,"dDurationMs":14260,"wWinId":1,"segs":[{"utf8":"[Music]"}]},
          {"tStartMs":18790,"wWinId":1,"aAppend":1,"segs":[{"utf8":"\n"}]},
          {"tStartMs":18800,"dDurationMs":7160,"wWinId":1,"segs":[{"utf8":"We're","acAsrConf":0},{"utf8":" no","tOffsetMs":239},{"utf8":" strangers","tOffsetMs":559},{"utf8":" to","tOffsetMs":1040}]}
        ]}"#;
        let lyrics = parse(auto).expect("auto captions");
        assert_eq!(lyrics.lines, ["We're no strangers to"]);
        assert_eq!(lyrics.starts, [18.8]);
        assert_eq!(lyrics.source, CAPTIONS);

        assert_eq!(
            parse(br#"{"events":[{"tStartMs":0,"segs":[{"utf8":"[Music]"}]}]}"#),
            None
        );
        assert_eq!(parse(br#"{"events":[]}"#), None);
        assert_eq!(parse(b"{}"), None);
        assert_eq!(parse(b"not json"), None);

        // negative timestamps, note-only lines, and CRLF breaks are normalised cleanly
        let edge = r#"{"events":[
          {"tStartMs":-500,"segs":[{"utf8":"Ignored"}]},
          {"tStartMs":1000,"segs":[{"utf8":"♪ \n ♪"}]},
          {"tStartMs":2500,"segs":[{"utf8":"First\r\n\r\nSecond"}]}
        ]}"#;
        let cleaned = parse(edge.as_bytes()).expect("edge captions");
        assert_eq!(cleaned.lines, ["First Second"]);
        assert_eq!(cleaned.starts, [2.5]);

        // out-of-order cues are sorted, absurd starts dropped and other note marks trimmed
        let unordered = r#"{"events":[
          {"tStartMs":3000,"segs":[{"utf8":"♫ Later ♫"}]},
          {"tStartMs":1e300,"segs":[{"utf8":"Never"}]},
          {"tStartMs":1000,"segs":[{"utf8":"🎵 Sooner"}]}
        ]}"#;
        let sorted = parse(unordered.as_bytes()).expect("unordered captions");
        assert_eq!(sorted.lines, ["Sooner", "Later"]);
        assert_eq!(sorted.starts, [1.0, 3.0]);
    }

    #[test]
    fn rejects_captions_over_max_lines() {
        let at_cap = parse(&many_events(formats::MAX_LINES, 0)).expect("at MAX_LINES");
        assert_eq!(at_cap.lines.len(), formats::MAX_LINES);
        assert_eq!(at_cap.starts.len(), formats::MAX_LINES);
        assert!(at_cap.within_limits());

        // non-lyric cues should not count against the line cap
        let at_cap_with_cues =
            parse(&many_events(formats::MAX_LINES, 2)).expect("cues do not trip cap");
        assert_eq!(at_cap_with_cues.lines.len(), formats::MAX_LINES);

        assert_eq!(parse(&many_events(formats::MAX_LINES + 1, 0)), None);
    }
}
