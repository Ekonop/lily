//! YouTube's player response, the parts of it read, and the choice of audio
//! format from it, which the Premium path shares.

use std::{borrow::Cow, fmt, sync::Arc};

use serde::{
    Deserialize, Deserializer,
    de::{self, IgnoredAny, MapAccess, SeqAccess, Visitor},
};

use super::ResolvedStream;
use crate::http::FetchError;

/// Core player mask fragments shared across the five request masks.
macro_rules! playability_mask {
    () => {
        "playabilityStatus(status,reason,errorScreen.playerErrorMessageRenderer.subreason(simpleText,runs.text))"
    };
}

macro_rules! plain_format_fields {
    () => {
        "itag,url,bitrate,mimeType,contentLength,approxDurationMs,loudnessDb,isDrc,audioChannels,audioTrack(audioIsDefault,id),xtags"
    };
}

macro_rules! audio_config_fields {
    () => {
        "audioConfig(loudnessDb,loudnessTargetLkfs)"
    };
}

/// Loudness alone, without streaming formats.
pub(crate) const LOUDNESS_FIELD_MASK: &str = concat!("playerConfig.", audio_config_fields!());

// caption track URLs alone, skipping formats and playability
pub(crate) const CAPTION_TRACKS_FIELD_MASK: &str =
    "captions.playerCaptionsTracklistRenderer.captionTracks(baseUrl,languageCode,kind)";

/// Plain client answers, omitting SABR and cipher fields.
pub(crate) const PLAIN_FIELD_MASK: &str = concat!(
    playability_mask!(),
    ",streamingData.adaptiveFormats(",
    plain_format_fields!(),
    "),playerConfig.",
    audio_config_fields!()
);

/// Signed-out web client answers that may serve scrambled URLs or SABR.
pub(crate) const SABR_FIELD_MASK: &str = concat!(
    playability_mask!(),
    ",streamingData(serverAbrStreamingUrl,adaptiveFormats(",
    plain_format_fields!(),
    ",signatureCipher,lastModified)),playerConfig(",
    audio_config_fields!(),
    ",mediaCommonConfig.mediaUstreamerRequestConfig.videoPlaybackUstreamerConfig)"
);

/// Signed-in non-remix web answers (`WEB_CREATOR`) without SABR or play-report fields.
pub(crate) const PREMIUM_FORMAT_MASK: &str = concat!(
    playability_mask!(),
    ",streamingData.adaptiveFormats(",
    plain_format_fields!(),
    ",signatureCipher),playerConfig.",
    audio_config_fields!()
);

/// Signed-in `WEB_REMIX` answers with play-report tracking and session state, without SABR.
pub(crate) const PREMIUM_FIELD_MASK: &str = concat!(
    playability_mask!(),
    ",streamingData.adaptiveFormats(",
    plain_format_fields!(),
    ",signatureCipher),playerConfig.",
    audio_config_fields!(),
    ",playbackTracking(videostatsPlaybackUrl.baseUrl,videostatsWatchtimeUrl.baseUrl,",
    "videostatsScheduledFlushWalltimeSeconds,videostatsDefaultFlushIntervalSeconds),",
    "responseContext.serviceTrackingParams"
);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlayerResponse {
    playability_status: PlayabilityStatus,
    streaming_data: Option<StreamingData>,
    player_config: Option<PlayerConfig>,
    /// For the play's report to reuse, read only then, so a shape that
    /// won't read costs that report rather than the song.
    pub playback_tracking: Option<Box<serde_json::value::RawValue>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlayabilityStatus {
    status: String,
    reason: Option<String>,
    /// Any shape, as it only words a refusal.
    error_screen: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StreamingData {
    #[serde(default, deserialize_with = "deserialize_audio_formats")]
    adaptive_formats: Vec<Format>,
    server_abr_streaming_url: Option<String>,
}

/// Borrows JSON strings directly from the input buffer whenever unescaped.
struct BorrowedStr<'de>(Cow<'de, str>);

impl<'de> Deserialize<'de> for BorrowedStr<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = BorrowedStr<'de>;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a string")
            }

            fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
                Ok(BorrowedStr(Cow::Borrowed(v)))
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(BorrowedStr(Cow::Owned(v.to_owned())))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(BorrowedStr(Cow::Owned(v)))
            }
        }
        deserializer.deserialize_str(V)
    }
}

/// Keeps only `audio/*` MIME types, discarding video MIME strings without allocating.
struct AudioMime(Option<String>);

impl<'de> Deserialize<'de> for AudioMime {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = AudioMime;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a MIME type string")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(AudioMime(v.starts_with("audio/").then(|| v.to_owned())))
            }

            fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
                Ok(AudioMime(v.starts_with("audio/").then_some(v)))
            }
        }
        deserializer.deserialize_str(V)
    }
}

/// Deserializes one `adaptiveFormats` element, dropping non-audio formats without
/// copying their URLs or remaining fields.
struct AudioFormatEntry(Option<Format>);

impl<'de> Deserialize<'de> for AudioFormatEntry {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = AudioFormatEntry;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an adaptiveFormat object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut skip = false;
                let mut itag: Option<u32> = None;
                let mut url: Option<Cow<'de, str>> = None;
                let mut signature_cipher: Option<Cow<'de, str>> = None;
                let mut mime_type: Option<String> = None;
                let mut bitrate: Option<u64> = None;
                let mut content_length: Option<Cow<'de, str>> = None;
                let mut approx_duration_ms: Option<Cow<'de, str>> = None;
                let mut loudness_db: Option<f32> = None;
                let mut is_drc = false;
                let mut audio_track: Option<AudioTrack> = None;
                let mut audio_channels: Option<u32> = None;
                let mut last_modified: Option<Cow<'de, str>> = None;
                let mut xtags: Option<Cow<'de, str>> = None;

                while let Some(key) = map.next_key::<BorrowedStr<'de>>()? {
                    if skip {
                        let _ = map.next_value::<IgnoredAny>()?;
                        continue;
                    }
                    match key.0.as_ref() {
                        "itag" => itag = Some(map.next_value()?),
                        "url" => url = map.next_value::<Option<BorrowedStr<'de>>>()?.map(|s| s.0),
                        "signatureCipher" => {
                            signature_cipher =
                                map.next_value::<Option<BorrowedStr<'de>>>()?.map(|s| s.0);
                        }
                        "mimeType" => {
                            let AudioMime(audio_mime) = map.next_value()?;
                            if let Some(m) = audio_mime {
                                mime_type = Some(m);
                            } else {
                                skip = true;
                            }
                        }
                        "bitrate" => bitrate = Some(map.next_value()?),
                        "contentLength" => {
                            content_length =
                                map.next_value::<Option<BorrowedStr<'de>>>()?.map(|s| s.0);
                        }
                        "approxDurationMs" => {
                            approx_duration_ms =
                                map.next_value::<Option<BorrowedStr<'de>>>()?.map(|s| s.0);
                        }
                        "loudnessDb" => loudness_db = map.next_value()?,
                        "isDrc" => is_drc = map.next_value::<Option<bool>>()?.unwrap_or(false),
                        "audioTrack" => audio_track = map.next_value()?,
                        "audioChannels" => audio_channels = map.next_value()?,
                        "lastModified" => {
                            last_modified =
                                map.next_value::<Option<BorrowedStr<'de>>>()?.map(|s| s.0);
                        }
                        "xtags" => {
                            xtags = map.next_value::<Option<BorrowedStr<'de>>>()?.map(|s| s.0);
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                if skip {
                    return Ok(AudioFormatEntry(None));
                }
                let itag = itag.ok_or_else(|| de::Error::missing_field("itag"))?;
                let mime_type = mime_type.ok_or_else(|| de::Error::missing_field("mimeType"))?;
                let bitrate = bitrate.ok_or_else(|| de::Error::missing_field("bitrate"))?;
                Ok(AudioFormatEntry(Some(Format {
                    itag,
                    url: url.map(Cow::into_owned),
                    signature_cipher: signature_cipher.map(Cow::into_owned),
                    mime_type,
                    bitrate,
                    content_length: content_length.map(Cow::into_owned),
                    approx_duration_ms: approx_duration_ms.map(Cow::into_owned),
                    loudness_db,
                    is_drc,
                    audio_track,
                    audio_channels,
                    last_modified: last_modified.map(Cow::into_owned),
                    xtags: xtags.map(Cow::into_owned),
                })))
            }
        }
        deserializer.deserialize_map(V)
    }
}

fn deserialize_audio_formats<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<Format>, D::Error> {
    struct V;
    impl<'de> Visitor<'de> for V {
        type Value = Vec<Format>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a sequence of adaptiveFormats")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut formats = Vec::with_capacity(8);
            while let Some(AudioFormatEntry(entry)) = seq.next_element()? {
                if let Some(format) = entry {
                    formats.push(format);
                }
            }
            Ok(formats)
        }
    }
    deserializer.deserialize_seq(V)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlayerConfig {
    audio_config: Option<AudioConfig>,
    media_common_config: Option<MediaCommonConfig>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AudioConfig {
    loudness_db: Option<f32>,
    loudness_target_lkfs: Option<f32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MediaCommonConfig {
    media_ustreamer_request_config: Option<MediaUstreamerRequestConfig>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MediaUstreamerRequestConfig {
    video_playback_ustreamer_config: Option<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct Format {
    pub itag: u32,
    pub url: Option<String>,
    /// `s`, `sp` and `url`, when the URL is scrambled.
    pub signature_cipher: Option<String>,
    mime_type: String,
    pub bitrate: u64,
    content_length: Option<String>,
    approx_duration_ms: Option<String>,
    loudness_db: Option<f32>,
    is_drc: bool,
    audio_track: Option<AudioTrack>,
    audio_channels: Option<u32>,
    last_modified: Option<String>,
    pub xtags: Option<String>,
}

// One deserialiser: a lone format reads through the same visitor as a response.
impl<'de> Deserialize<'de> for Format {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        AudioFormatEntry::deserialize(deserializer)?
            .0
            .ok_or_else(|| de::Error::custom("not an audio format"))
    }
}

#[derive(Deserialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
struct AudioTrack {
    #[serde(default)]
    audio_is_default: bool,
}

impl Format {
    fn is_opus(&self) -> bool {
        self.mime_type.starts_with("audio/webm") && self.mime_type.contains("opus")
    }

    /// AAC-LC only: Symphonia decodes no other AAC, so HE-AAC (`mp4a.40.5`,
    /// itag 139, the only AAC under the Low cap) fails or plays muffled. The
    /// quotes keep out `mp4a.40.29`.
    fn is_aac(&self) -> bool {
        self.mime_type.starts_with("audio/mp4") && self.mime_type.contains("\"mp4a.40.2\"")
    }

    pub fn has_url(&self) -> bool {
        self.url.is_some() || self.signature_cipher.is_some()
    }

    pub fn content_length(&self) -> Option<u64> {
        self.content_length.as_deref()?.parse().ok()
    }

    pub fn duration_ms(&self) -> Option<i64> {
        self.approx_duration_ms.as_deref()?.parse().ok()
    }

    pub fn last_modified(&self) -> Option<u64> {
        self.last_modified.as_deref()?.parse().ok()
    }

    /// Not a dynamic-range compressed variant or surround mix, which the
    /// decoders can't play.
    fn plain(&self) -> bool {
        !self.is_drc && self.audio_channels.is_none_or(|c| c <= 2)
    }

    fn is_default_track(&self) -> bool {
        self.audio_track.as_ref().is_none_or(|t| t.audio_is_default)
    }

    /// Tagged `acont=original`, either as text or as the usual base64 protobuf
    /// of key/value pairs.
    fn is_original(&self) -> bool {
        let Some(xtags) = self.xtags.as_deref() else {
            return false;
        };
        if xtags.is_empty() {
            return false;
        }
        if xtags
            .split([':', ',', ';', '&'])
            .any(|t| t == "acont=original")
        {
            return true;
        }
        // Decodes typical xtags on the stack (0 heap allocs), falling back only for huge tags.
        let mut stack = [0u8; 256];
        if let Some(n) = crate::proto::decode_base64url_into(xtags, &mut stack) {
            return has_original_tag(&stack[..n]);
        }
        xtags.len() > 340
            && crate::proto::decode_base64url(xtags).is_some_and(|bytes| has_original_tag(&bytes))
    }
}

fn has_original_tag(mut rest: &[u8]) -> bool {
    use crate::proto::field_range;
    fn field(bytes: &[u8], n: u64) -> Option<&[u8]> {
        field_range(bytes, n).map(|r| &bytes[r])
    }
    // Walks the repeated pairs in place rather than collecting them.
    while let Some(r) = field_range(rest, 1) {
        let pair = &rest[r.clone()];
        if field(pair, 1) == Some(b"acont") && field(pair, 2) == Some(b"original") {
            return true;
        }
        rest = &rest[r.end..];
    }
    false
}

/// Which formats carry the track to play: the original when a usable one's
/// tagged, as YouTube sometimes marks an auto-dub default, else the default.
/// Caches `is_original` in a bitmask so base64/protobuf decoding runs at most once per format.
fn wanted_track(
    formats: &[Format],
    usable: impl Fn(&Format) -> bool,
) -> impl Fn(usize, &Format) -> bool + Copy {
    let mut original_bits = 0u64;
    let mut any_original = false;
    for (idx, f) in formats.iter().enumerate() {
        if f.plain() && usable(f) && f.is_original() {
            if idx < 64 {
                original_bits |= 1u64 << idx;
            }
            if f.is_opus() || f.is_aac() {
                any_original = true;
            }
        }
    }
    move |idx: usize, f: &Format| {
        f.plain()
            && if any_original {
                if idx < 64 {
                    (original_bits & (1u64 << idx)) != 0
                } else {
                    f.is_original()
                }
            } else {
                f.is_default_track()
            }
    }
}

/// Format `itag` of the wanted track, for carrying on with the same stream.
pub(super) fn same_format(
    formats: &[Format],
    itag: u32,
    usable: impl Fn(&Format) -> bool,
) -> Option<&Format> {
    let wanted = wanted_track(formats, &usable);
    formats
        .iter()
        .enumerate()
        .find(|&(idx, f)| f.itag == itag && usable(f) && wanted(idx, f))
        .map(|(_, f)| f)
}

impl PlayerResponse {
    pub fn audio_formats(&self) -> &[Format] {
        self.streaming_data
            .as_ref()
            .map_or(&[], |s| s.adaptive_formats.as_slice())
    }

    pub fn sabr_address(&self) -> Option<&str> {
        self.streaming_data
            .as_ref()?
            .server_abr_streaming_url
            .as_deref()
    }

    pub fn sabr_config(&self) -> Option<Vec<u8>> {
        let encoded = self
            .player_config
            .as_ref()?
            .media_common_config
            .as_ref()?
            .media_ustreamer_request_config
            .as_ref()?
            .video_playback_ustreamer_config
            .as_deref()?;
        crate::proto::decode_base64url(encoded)
    }

    fn loudness_db(&self) -> Option<f32> {
        self.player_config
            .as_ref()
            .and_then(|c| c.audio_config.as_ref())
            .and_then(|a| a.loudness_db)
    }

    /// Moves web-client `-7 LKFS` loudness to the plain clients' `-14 LKFS`.
    fn loudness_shift(&self) -> f32 {
        self.player_config
            .as_ref()
            .and_then(|c| c.audio_config.as_ref())
            .and_then(|a| a.loudness_target_lkfs)
            .map_or(0.0, |target| target + 14.0)
    }

    pub fn stream(
        &self,
        format: &Format,
        url: String,
        user_agent: &str,
        premium: bool,
    ) -> ResolvedStream {
        let (mime, codec) = if format.is_opus() {
            ("audio/webm", "Opus")
        } else {
            ("audio/mp4", "AAC")
        };
        let shift = self.loudness_shift();
        ResolvedStream {
            url,
            size: format.content_length().unwrap_or(0),
            mime: mime.into(),
            headers: vec![("User-Agent".into(), user_agent.into())],
            codec: codec.into(),
            bitrate_kbps: format.bitrate as f64 / 1000.0,
            duration: format
                .approx_duration_ms
                .as_deref()
                .and_then(|ms| ms.parse::<f64>().ok())
                .map(|ms| ms / 1000.0)
                .filter(|secs| secs.is_finite() && (0.0..=86_400.0).contains(secs)),
            loudness_db: format
                .loudness_db
                .or_else(|| self.loudness_db())
                .map(|db| db + shift),
            levelled: Some(true),
            premium,
            itag: format.itag,
            file: None,
            client: None,
            web_client: None,
            head: Arc::default(),
            redirected_url: Arc::default(),
            asked: None,
            sabr: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoudnessResponse {
    player_config: Option<PlayerConfig>,
}

/// Parses a loudness-only player response, shifted to `-14 LKFS`.
pub(crate) fn parse_loudness(json: &str) -> Option<f32> {
    let response: LoudnessResponse = serde_json::from_str(json).ok()?;
    let audio = response.player_config?.audio_config?;
    let db = audio.loudness_db?;
    let shift = audio
        .loudness_target_lkfs
        .map_or(0.0, |target| target + 14.0);
    Some(db + shift)
}

/// Parses a player response, failing with YouTube's reason if unplayable.
pub(crate) fn parse_response(json: &str) -> Result<PlayerResponse, FetchError> {
    let mut response: PlayerResponse =
        serde_json::from_str(json).map_err(|e| format!("unexpected player response: {e}"))?;
    let status = &mut response.playability_status;
    if status.status != "OK" {
        let reason =
            (status.reason.take()).unwrap_or_else(|| format!("not playable ({})", status.status));
        let detail = (status.error_screen.as_ref().map(subreason)).unwrap_or_default();
        return Err(FetchError {
            lasting: lasting(&status.status, &format!("{reason} {detail}")),
            message: reason,
            offline: false,
        });
    }
    Ok(response)
}

/// The detail under a refusal's reason, such as throttling's "try again later".
fn subreason(screen: &serde_json::Value) -> String {
    let text = &screen["playerErrorMessageRenderer"]["subreason"];
    match text["simpleText"].as_str() {
        Some(simple) => simple.to_owned(),
        None => (text["runs"].as_array().into_iter().flatten())
            .filter_map(|run| run["text"].as_str())
            .collect(),
    }
}

/// Taken down, private, region-blocked or age-gated; never a bot check,
/// throttling or a client cut off.
fn lasting(status: &str, words: &str) -> bool {
    let words = words.to_lowercase();
    let says = |phrases: &[&str]| phrases.iter().any(|p| words.contains(p));
    if says(&["try again", "content isn", "content is not", "this app"]) {
        return false;
    }
    match status {
        "ERROR" | "UNPLAYABLE" | "AGE_CHECK_REQUIRED" | "AGE_VERIFICATION_REQUIRED" => true,
        "LOGIN_REQUIRED" => says(&["your age", "age-restricted", "inappropriate", "private"]),
        _ => false,
    }
}

/// The best plain-URL stream of a player response, or with `itag`, that
/// one. A client that answers with scrambled URLs only counts as having none.
pub(super) fn parse(
    json: &str,
    user_agent: &str,
    max_kbps: Option<u64>,
    itag: Option<u32>,
) -> Result<ResolvedStream, FetchError> {
    let response = parse_response(json)?;
    let formats = response.audio_formats();
    let format = match itag {
        Some(itag) => same_format(formats, itag, |f| f.url.is_some()),
        None => best_audio(formats, max_kbps, false),
    }
    .ok_or("no playable audio stream")?;
    let url = format.url.clone().ok_or("no playable audio stream")?;
    Ok(response.stream(format, url, user_agent, false))
}

/// The highest-bitrate plain Opus stream, else the best AAC. With `over_sabr`,
/// formats without a direct URL still count.
pub(crate) fn best_audio(
    formats: &[Format],
    max_kbps: Option<u64>,
    over_sabr: bool,
) -> Option<&Format> {
    best_audio_where(formats, max_kbps, over_sabr, |_| true)
}

/// [`best_audio`] among the formats `keep` allows, with the track still
/// picked from all of them.
pub(crate) fn best_audio_where(
    formats: &[Format],
    max_kbps: Option<u64>,
    over_sabr: bool,
    keep: fn(&Format) -> bool,
) -> Option<&Format> {
    let usable = move |f: &Format| over_sabr || f.has_url();
    let wanted = wanted_track(formats, usable);
    let candidates = move |codec: fn(&Format) -> bool| {
        formats
            .iter()
            .enumerate()
            .filter(move |&(idx, f)| codec(f) && keep(f) && usable(f) && wanted(idx, f))
            .map(|(_, f)| f)
    };
    let pick = |codec: fn(&Format) -> bool| {
        candidates(codec)
            .filter(|f| max_kbps.is_none_or(|kbps| f.bitrate <= kbps * 1000))
            .max_by_key(|f| (f.bitrate, f.itag))
            .or_else(|| candidates(codec).min_by_key(|f| f.bitrate))
    };
    pick(Format::is_opus).or_else(|| pick(Format::is_aac))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(formats: &str) -> String {
        format!(
            r#"{{"playabilityStatus":{{"status":"OK"}},
                "streamingData":{{"adaptiveFormats":[{formats}]}},
                "playerConfig":{{"audioConfig":{{"loudnessDb":-2.5}}}}}}"#
        )
    }

    const AAC: &str = r#"{"itag":140,"url":"https://a/140","mimeType":"audio/mp4; codecs=\"mp4a.40.2\"",
        "bitrate":137064,"contentLength":"5983881","approxDurationMs":"369626"}"#;
    const OPUS: &str = r#"{"itag":251,"url":"https://a/251","mimeType":"audio/webm; codecs=\"opus\"",
        "bitrate":146460,"contentLength":"6214234","approxDurationMs":"369641","loudnessDb":4.5}"#;
    const OPUS_DRC: &str = r#"{"itag":251,"url":"https://a/drc","mimeType":"audio/webm; codecs=\"opus\"",
        "bitrate":150000,"isDrc":true}"#;
    const VIDEO: &str = r#"{"itag":248,"url":"https://a/248","mimeType":"video/webm; codecs=\"vp9\"",
        "bitrate":2000000}"#;
    const PREMIUM: &str = r#"{"itag":774,"signatureCipher":"s=abc&sp=sig&url=https%3A%2F%2Fa%2F774",
        "mimeType":"audio/webm; codecs=\"opus\"","bitrate":260000}"#;

    const UA: &str = "test";
    const OPUS_LOW: &str = r#"{"itag":249,"url":"https://a/249","mimeType":"audio/webm; codecs=\"opus\"",
        "bitrate":52000}"#;

    #[test]
    fn prefers_opus() {
        let stream = parse(
            &response(&[AAC, OPUS, OPUS_DRC, VIDEO].join(",")),
            UA,
            None,
            None,
        )
        .unwrap();
        assert_eq!(stream.url, "https://a/251");
        assert_eq!(stream.mime, "audio/webm");
        assert_eq!(stream.size, 6214234);
        assert_eq!(stream.loudness_db, Some(4.5));
        assert_eq!(stream.duration, Some(369.641));
        assert!(!stream.premium);
        assert_eq!(stream.client, None);
        assert_eq!(stream.web_client, None);
        assert_eq!(stream.headers[0].1, UA, "downloads as the same client");
    }

    #[test]
    fn caps_the_bitrate_for_lower_qualities() {
        let all = response(&[AAC, OPUS, OPUS_LOW].join(","));
        assert_eq!(
            parse(&all, UA, Some(64), None).unwrap().url,
            "https://a/249"
        );
        assert_eq!(
            parse(&all, UA, Some(192), None).unwrap().url,
            "https://a/251"
        );
        assert_eq!(
            parse(&response(&[AAC, OPUS].join(",")), UA, Some(64), None)
                .unwrap()
                .url,
            "https://a/251",
            "nothing within the cap, so the lowest Opus"
        );
    }

    #[test]
    fn skips_aac_and_surround_the_decoders_refuse() {
        const HE_AAC: &str = r#"{"itag":139,"url":"https://a/139","mimeType":"audio/mp4; codecs=\"mp4a.40.5\"",
            "bitrate":50000}"#;
        const SURROUND: &str = r#"{"itag":258,"url":"https://a/258","mimeType":"audio/mp4; codecs=\"mp4a.40.2\"",
            "bitrate":384000,"audioChannels":6}"#;
        let all = response(&[HE_AAC, AAC, SURROUND].join(","));
        assert_eq!(
            parse(&all, UA, Some(64), None).unwrap().url,
            "https://a/140"
        );
        assert_eq!(parse(&all, UA, None, None).unwrap().url, "https://a/140");
    }

    #[test]
    fn falls_back_to_aac() {
        let stream = parse(&response(&[AAC, VIDEO].join(",")), UA, None, None).unwrap();
        assert_eq!(stream.url, "https://a/140");
        assert_eq!(stream.codec, "AAC");
        assert_eq!(
            stream.loudness_db,
            Some(-2.5),
            "uses the player-wide loudness"
        );
    }

    #[test]
    fn scrambled_urls_count_as_none() {
        assert_eq!(
            parse(&response(PREMIUM), UA, None, None)
                .unwrap_err()
                .message,
            "no playable audio stream"
        );
    }

    #[test]
    fn picks_scrambled_premium_formats() {
        let response = parse_response(&response(&[OPUS, PREMIUM].join(","))).unwrap();
        let best = best_audio(response.audio_formats(), None, false).unwrap();
        assert_eq!(best.itag, 774);
        assert!(best.signature_cipher.is_some());
    }

    #[test]
    fn shifts_web_client_loudness_to_minus_14_lkfs() {
        let json = format!(
            r#"{{"playabilityStatus":{{"status":"OK"}},
                "streamingData":{{"adaptiveFormats":[{AAC}]}},
                "playerConfig":{{"audioConfig":{{"loudnessDb":-3.5,"loudnessTargetLkfs":-7}}}}}}"#
        );
        let stream = parse(&json, UA, None, None).unwrap();
        assert_eq!(stream.loudness_db, Some(3.5));
        assert_eq!(stream.levelled, Some(true));
        assert_eq!(stream.levelled_loudness_db(), Some(3.5));

        let plain_target = json.replace("-7", "-14");
        let stream = parse(&plain_target, UA, None, None).unwrap();
        assert_eq!(stream.loudness_db, Some(-3.5));
    }

    #[test]
    fn reads_sabr_fields_and_picks_url_less_formats_over_sabr() {
        let json = r#"{"playabilityStatus":{"status":"OK"},
            "streamingData":{
                "serverAbrStreamingUrl":"https://rr1.googlevideo.com/videoplayback?n=abc",
                "adaptiveFormats":[{"itag":251,"mimeType":"audio/webm; codecs=\"opus\"",
                    "bitrate":140000,"contentLength":"12345","approxDurationMs":"60000",
                    "lastModified":"1700000000000000","xtags":"acont=original"}]},
            "playerConfig":{"mediaCommonConfig":{"mediaUstreamerRequestConfig":{
                "videoPlaybackUstreamerConfig":"AQID"}}}}"#;
        let resp = parse_response(json).unwrap();
        assert_eq!(
            resp.sabr_address(),
            Some("https://rr1.googlevideo.com/videoplayback?n=abc")
        );
        assert_eq!(resp.sabr_config().as_deref(), Some(&[1, 2, 3][..]));
        assert!(best_audio(resp.audio_formats(), None, false).is_none());
        let picked = best_audio(resp.audio_formats(), None, true).unwrap();
        assert_eq!(picked.itag, 251);
        assert_eq!(picked.last_modified(), Some(1_700_000_000_000_000));
        assert_eq!(picked.xtags.as_deref(), Some("acont=original"));
        assert!(PREMIUM_FIELD_MASK.starts_with(PREMIUM_FORMAT_MASK));
    }

    #[test]
    fn split_player_masks_are_balanced_and_omit_unneeded_fields() {
        for mask in [
            LOUDNESS_FIELD_MASK,
            CAPTION_TRACKS_FIELD_MASK,
            PLAIN_FIELD_MASK,
            SABR_FIELD_MASK,
            PREMIUM_FORMAT_MASK,
            PREMIUM_FIELD_MASK,
        ] {
            let mut depth = 0i32;
            for ch in mask.chars() {
                assert!(!ch.is_whitespace(), "unexpected whitespace in mask: {mask}");
                match ch {
                    '(' => depth += 1,
                    ')' => {
                        depth -= 1;
                        assert!(depth >= 0, "unbalanced parens in mask: {mask}");
                    }
                    _ => {}
                }
            }
            assert_eq!(depth, 0, "unclosed parens in mask: {mask}");
        }
        assert!(!LOUDNESS_FIELD_MASK.contains("adaptiveFormats"));
        assert!(!LOUDNESS_FIELD_MASK.contains("playabilityStatus"));
        assert!(!CAPTION_TRACKS_FIELD_MASK.contains("adaptiveFormats"));
        assert!(!CAPTION_TRACKS_FIELD_MASK.contains("playabilityStatus"));
        assert!(!PLAIN_FIELD_MASK.contains("signatureCipher"));
        assert!(!PLAIN_FIELD_MASK.contains("serverAbrStreamingUrl"));
        assert!(!PLAIN_FIELD_MASK.contains("playbackTracking"));
        assert!(SABR_FIELD_MASK.contains("serverAbrStreamingUrl"));
        assert!(SABR_FIELD_MASK.contains("videoPlaybackUstreamerConfig"));
        assert!(!SABR_FIELD_MASK.contains("playbackTracking"));
        assert!(PREMIUM_FORMAT_MASK.contains("signatureCipher"));
        assert!(!PREMIUM_FORMAT_MASK.contains("serverAbrStreamingUrl"));
        assert!(!PREMIUM_FORMAT_MASK.contains("playbackTracking"));
        assert!(PREMIUM_FIELD_MASK.starts_with(PREMIUM_FORMAT_MASK));
        assert!(PREMIUM_FIELD_MASK.contains("playbackTracking("));
        assert!(PREMIUM_FIELD_MASK.contains("responseContext.serviceTrackingParams"));
    }

    #[test]
    fn skips_dubbed_track_with_omitted_audio_is_default() {
        const DUBBED: &str = r#"{"itag":251,"url":"https://a/dub","mimeType":"audio/webm; codecs=\"opus\"",
            "bitrate":160000,"audioTrack":{"id":"es.4"}}"#;
        const DEFAULT: &str = r#"{"itag":251,"url":"https://a/orig","mimeType":"audio/webm; codecs=\"opus\"",
            "bitrate":140000,"audioTrack":{"id":"en.4","audioIsDefault":true}}"#;
        let stream = parse(&response(&[DUBBED, DEFAULT].join(",")), UA, None, None).unwrap();
        assert_eq!(stream.url, "https://a/orig");
        assert!(parse(&response(DUBBED), UA, None, None).is_err());
    }

    /// The wire form: base64url protobuf of repeated `{1: key, 2: value}` pairs.
    fn xtags(pairs: &[(&str, &str)]) -> String {
        use base64::Engine as _;
        let mut out = Vec::new();
        for (key, value) in pairs {
            let mut pair = Vec::new();
            crate::proto::push_bytes_field(&mut pair, 1, key.as_bytes());
            crate::proto::push_bytes_field(&mut pair, 2, value.as_bytes());
            crate::proto::push_bytes_field(&mut out, 1, &pair);
        }
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(out)
    }

    fn track(url: &str, default: bool, tags: &str) -> String {
        format!(
            r#"{{"itag":251,"url":"https://a/{url}","mimeType":"audio/webm; codecs=\"opus\"",
            "bitrate":140000,"audioTrack":{{"audioIsDefault":{default}}},"xtags":"{tags}"}}"#
        )
    }

    #[test]
    fn prefers_the_original_track_over_a_default_dub() {
        let dub = xtags(&[("acont", "dubbed-auto"), ("lang", "es")]);
        let original = xtags(&[("lang", "en"), ("acont", "original")]);
        for tags in [
            original.as_str(),
            "acont=original",
            "lang=en:acont=original",
        ] {
            let all = response(&[track("dub", true, &dub), track("orig", false, tags)].join(","));
            assert_eq!(parse(&all, UA, None, None).unwrap().url, "https://a/orig");
            assert_eq!(
                parse(&all, UA, None, Some(251)).unwrap().url,
                "https://a/orig",
                "carries on with the same track"
            );
        }
    }

    #[test]
    fn reads_tags_as_youtube_sends_them() {
        // YouTube's own tag for a compressed variant: {1: {1: "drc", 2: "1"}}.
        assert_eq!(xtags(&[("drc", "1")]), "CggKA2RyYxIBMQ");
        let drc: Format = serde_json::from_str(&track("drc", true, "CggKA2RyYxIBMQ")).unwrap();
        assert!(!drc.is_original());
    }

    #[test]
    fn falls_back_to_the_default_track_without_an_original_tag() {
        for junk in ["", "%%%", "AAAA", "CgA", "acont=originally", "_-_-"] {
            let all = response(&[track("other", false, junk), track("def", true, junk)].join(","));
            assert_eq!(parse(&all, UA, None, None).unwrap().url, "https://a/def");
        }
        let untracked = response(&[AAC, OPUS].join(","));
        assert_eq!(
            parse(&untracked, UA, None, None).unwrap().url,
            "https://a/251"
        );
        // An original nobody can fetch doesn't knock out the default.
        let unplayable = r#"{"itag":251,"signatureCipher":"s=a","mimeType":"audio/webm; codecs=\"opus\"",
            "bitrate":140000,"audioTrack":{"audioIsDefault":false},"xtags":"acont=original"}"#;
        let all = response(&[track("def", true, ""), unplayable.to_owned()].join(","));
        let formats = parse_response(&all).unwrap();
        assert_eq!(
            same_format(formats.audio_formats(), 251, |f| f.url.is_some())
                .and_then(|f| f.url.as_deref()),
            Some("https://a/def")
        );
        let bare = unplayable.replace(r#""signatureCipher":"s=a","#, "");
        let all = response(&[track("def", true, ""), bare].join(","));
        assert_eq!(parse(&all, UA, None, None).unwrap().url, "https://a/def");
    }

    #[test]
    fn parses_loudness_only_response_and_shifts_target() {
        assert_eq!(
            parse_loudness(r#"{"playerConfig":{"audioConfig":{"loudnessDb":-2.5}}}"#),
            Some(-2.5)
        );
        assert_eq!(
            parse_loudness(
                r#"{"playerConfig":{"audioConfig":{"loudnessDb":-3.5,"loudnessTargetLkfs":-7}}}"#
            ),
            Some(3.5)
        );
        assert_eq!(parse_loudness(r#"{"playerConfig":{}}"#), None);
        assert_eq!(parse_loudness("not json"), None);
    }

    #[test]
    fn carries_on_with_the_same_format_only() {
        let all = response(&[AAC, OPUS, OPUS_LOW].join(","));
        let stream = parse(&all, UA, None, Some(249)).unwrap();
        assert_eq!(stream.url, "https://a/249", "not the best");
        assert!(parse(&all, UA, None, Some(250)).is_err(), "not offered");
        assert!(
            parse(&response(PREMIUM), UA, None, Some(774)).is_err(),
            "scrambled"
        );
        let drc_first = response(&[OPUS_DRC, OPUS].join(","));
        assert_eq!(
            parse(&drc_first, UA, None, Some(251)).unwrap().url,
            "https://a/251",
            "not the compressed variant"
        );
    }

    #[test]
    fn plays_whatever_shape_the_tracking_takes() {
        let json = response(OPUS).replacen(
            '{',
            r#"{"playbackTracking":{"videostatsPlaybackUrl":{},"videostatsDefaultFlushIntervalSeconds":2.5},"#,
            1,
        );
        assert_eq!(parse(&json, UA, None, None).unwrap().url, "https://a/251");
        assert!(parse_response(&json).unwrap().playback_tracking.is_some());
    }

    #[test]
    fn reports_unplayable_reason() {
        let json = r#"{"playabilityStatus":{"status":"LOGIN_REQUIRED","reason":"Sign in to confirm your age"}}"#;
        let refused = parse(json, UA, None, None).unwrap_err();
        assert_eq!(refused.message, "Sign in to confirm your age");
        assert!(refused.lasting);
        let none = parse(&response(VIDEO), UA, None, None).unwrap_err();
        assert_eq!(none.message, "no playable audio stream");
        assert!(!none.lasting);
    }

    #[test]
    fn tells_lasting_refusals_from_passing_ones() {
        assert!(lasting("ERROR", "Video unavailable"));
        assert!(lasting(
            "UNPLAYABLE",
            "The uploader has not made this video available in your country"
        ));
        assert!(lasting("LOGIN_REQUIRED", "This video is private"));
        assert!(
            !lasting(
                "LOGIN_REQUIRED",
                "Sign in to confirm you\u{2019}re not a bot"
            ),
            "a bot check"
        );
        assert!(
            !lasting("ERROR", "This content isn't available, try again later."),
            "throttling"
        );
        assert!(
            !lasting("UNPLAYABLE", "This content isn\u{2019}t available."),
            "throttling without a word of when"
        );
        assert!(
            !lasting(
                "UNPLAYABLE",
                "The following content is not available on this app."
            ),
            "a client cut off"
        );
        assert!(!lasting("LIVE_STREAM_OFFLINE", ""));

        let throttled = r#"{"playabilityStatus":{"status":"ERROR","reason":"Video unavailable",
            "errorScreen":{"playerErrorMessageRenderer":{"subreason":{"runs":[
                {"text":"This content isn't available, "},{"text":"try again later."}]}}}}}"#;
        let error = parse(throttled, UA, None, None).unwrap_err();
        assert_eq!(error.message, "Video unavailable");
        assert!(!error.lasting, "said in the detail");
        let odd = r#"{"playabilityStatus":{"status":"ERROR","reason":"Video unavailable",
            "errorScreen":{"playerErrorMessageRenderer":{"subreason":7}}}}"#;
        assert!(
            parse(odd, UA, None, None).unwrap_err().lasting,
            "read leniently"
        );
    }

    #[test]
    fn filters_out_of_range_and_non_finite_approx_durations() {
        let make = |ms: &str| {
            format!(
                r#"{{"playabilityStatus":{{"status":"OK"}},"streamingData":{{"adaptiveFormats":[{{"itag":251,"url":"https://rr1.googlevideo.com/v","mimeType":"audio/webm; codecs=\"opus\"","bitrate":128000,"approxDurationMs":"{ms}"}}]}}}}"#
            )
        };
        assert_eq!(
            parse(&make("215000"), UA, None, None).unwrap().duration,
            Some(215.0)
        );
        assert_eq!(
            parse(&make("86400000"), UA, None, None).unwrap().duration,
            Some(86_400.0)
        );
        for bad in ["-1000", "86400001", "NaN", "inf", "1e309"] {
            assert_eq!(
                parse(&make(bad), UA, None, None).unwrap().duration,
                None,
                "{bad}"
            );
        }
    }
}
