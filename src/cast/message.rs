//! Cast V2 protobuf framing, queue item payloads, and receiver/media status parsers

use std::sync::OnceLock;

use serde_json::{Map, Value as Json, json};

use crate::api::{Track, resize_thumb};
use crate::http;
use crate::proto::{self, Value as PbValue};
use crate::streams::ResolvedStream;

pub(super) const SENDER: &str = "sender-0";
pub(super) const RECEIVER: &str = "receiver-0";

/// Receivers refuse anything bigger, so a header claiming more is broken or hostile.
const MAX_LENGTH: usize = 64 * 1024;

/// Big enough for a TV's player screen.
const ARTWORK_EDGE: u32 = 720;

const REFUSALS: &[&str] = &[
    "LOAD_FAILED",
    "LOAD_CANCELLED",
    "INVALID_REQUEST",
    "INVALID_PLAYER_STATE",
    "ERROR",
];

pub(super) mod ns {
    pub const CONNECTION: &str = "urn:x-cast:com.google.cast.tp.connection";
    pub const HEARTBEAT: &str = "urn:x-cast:com.google.cast.tp.heartbeat";
    pub const RECEIVER: &str = "urn:x-cast:com.google.cast.receiver";
    pub const MEDIA: &str = "urn:x-cast:com.google.cast.media";
}

/// One Cast V2 text message; every namespace Lily speaks uses JSON so binary payloads are skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CastMessage {
    pub source: String,
    pub destination: String,
    pub namespace: String,
    pub payload: String,
}

impl CastMessage {
    pub(super) fn new(
        destination: impl Into<String>,
        namespace: impl Into<String>,
        payload: impl Into<String>,
    ) -> Self {
        Self::with_source(SENDER, destination, namespace, payload)
    }

    pub(super) fn with_source(
        source: impl Into<String>,
        destination: impl Into<String>,
        namespace: impl Into<String>,
        payload: impl Into<String>,
    ) -> Self {
        Self {
            source: source.into(),
            destination: destination.into(),
            namespace: namespace.into(),
            payload: payload.into(),
        }
    }

    pub(super) fn decode(body: &[u8]) -> Option<Self> {
        let fields = proto::parse_fields(body)?;
        let payload_type = match fields.iter().find(|&&(field, _)| field == 5) {
            None => 0,
            Some(&(_, PbValue::Varint(kind))) => kind,
            Some(_) => return None,
        };
        if payload_type != 0 {
            return None;
        }
        let field_bytes = |wanted: u64| {
            fields.iter().find_map(|&(field, value)| match value {
                PbValue::Bytes(bytes) if field == wanted => Some(bytes),
                _ => None,
            })
        };
        Some(Self {
            source: String::from_utf8_lossy(field_bytes(2)?).into_owned(),
            destination: String::from_utf8_lossy(field_bytes(3)?).into_owned(),
            namespace: String::from_utf8_lossy(field_bytes(4)?).into_owned(),
            payload: String::from_utf8_lossy(field_bytes(6)?).into_owned(),
        })
    }

    /// None when the frame is bigger than receivers accept.
    pub(super) fn framed(&self) -> Option<Vec<u8>> {
        let cap = 20
            + self.source.len()
            + self.destination.len()
            + self.namespace.len()
            + self.payload.len();
        let mut out = Vec::with_capacity(cap);
        out.extend_from_slice(&[0u8; 4]);
        // protocol_version CASTV2_1_0 and payload_type STRING are both 0, but proto2 requires emitting them
        proto::push_varint_field(&mut out, 1, 0);
        proto::push_bytes_field(&mut out, 2, self.source.as_bytes());
        proto::push_bytes_field(&mut out, 3, self.destination.as_bytes());
        proto::push_bytes_field(&mut out, 4, self.namespace.as_bytes());
        proto::push_varint_field(&mut out, 5, 0);
        proto::push_bytes_field(&mut out, 6, self.payload.as_bytes());
        let body_len = out.len() - 4;
        if body_len > MAX_LENGTH {
            return None;
        }
        out[..4].copy_from_slice(&(body_len as u32).to_be_bytes());
        Some(out)
    }

    pub(super) fn length_of_header(header: &[u8]) -> Option<usize> {
        let raw: [u8; 4] = header.try_into().ok()?;
        let len = u32::from_be_bytes(raw) as usize;
        (1..=MAX_LENGTH).contains(&len).then_some(len)
    }

    pub(super) fn object(&self) -> Option<Map<String, Json>> {
        serde_json::from_str::<Map<String, Json>>(&self.payload).ok()
    }

    /// Pre-encoded static control frames for `RECEIVER`, avoiding repeat JSON/protobuf work.
    pub(super) fn ping_frame() -> &'static [u8] {
        static FRAME: OnceLock<Vec<u8>> = OnceLock::new();
        FRAME.get_or_init(|| {
            Self::new(RECEIVER, ns::HEARTBEAT, r#"{"type":"PING"}"#)
                .framed()
                .expect("static PING frame fits")
        })
    }

    pub(super) fn pong_frame() -> &'static [u8] {
        static FRAME: OnceLock<Vec<u8>> = OnceLock::new();
        FRAME.get_or_init(|| {
            Self::new(RECEIVER, ns::HEARTBEAT, r#"{"type":"PONG"}"#)
                .framed()
                .expect("static PONG frame fits")
        })
    }

    pub(super) fn connect_frame() -> &'static [u8] {
        static FRAME: OnceLock<Vec<u8>> = OnceLock::new();
        FRAME.get_or_init(|| {
            Self::new(RECEIVER, ns::CONNECTION, r#"{"type":"CONNECT"}"#)
                .framed()
                .expect("static CONNECT frame fits")
        })
    }
}

/// A track formatted for the Default Media Receiver to fetch straight from googlevideo.
#[derive(Debug, Clone, PartialEq)]
pub struct CastItem {
    url: String,
    content_type: &'static str,
    title: String,
    artist: String,
    album: Option<String>,
    artwork: Option<String>,
    duration: Option<f64>,
}

impl CastItem {
    /// None for SABR, local files, off-allowlist URLs, or codecs receivers won't play.
    pub fn new(track: &Track, stream: &ResolvedStream) -> Option<Self> {
        if stream.sabr.is_some() || stream.file.is_some() || !http::allowed(&stream.url) {
            return None;
        }
        let content_type = if stream.codec.eq_ignore_ascii_case("opus") {
            "audio/webm"
        } else if stream.codec.eq_ignore_ascii_case("aac") {
            "audio/mp4"
        } else {
            return None;
        };
        let album_name = track.album_name();
        let album = (!album_name.is_empty()).then(|| album_name.to_owned());
        let artwork = track
            .thumb
            .as_deref()
            .map(|url| resize_thumb(url, ARTWORK_EDGE))
            .filter(|url| http::allowed(url));
        let secs = track.seconds();
        let duration = if secs > 0.0 {
            Some(secs)
        } else {
            stream.duration
        };
        Some(Self {
            url: stream.url.clone(),
            content_type,
            title: track.title.clone(),
            artist: track.artist_names(),
            album,
            artwork,
            duration,
        })
    }

    pub fn is_current(&self, status: &CastMediaStatus) -> bool {
        status.content_id.as_deref() == Some(self.url.as_str())
    }

    /// metadataType 3 is a music track.
    pub fn json(&self, autoplay: bool) -> Json {
        let mut metadata = Map::new();
        metadata.insert("metadataType".into(), json!(3));
        metadata.insert("title".into(), Json::String(self.title.clone()));
        metadata.insert("artist".into(), Json::String(self.artist.clone()));
        if let Some(album) = &self.album {
            metadata.insert("albumName".into(), Json::String(album.clone()));
        }
        if let Some(artwork) = &self.artwork {
            metadata.insert("images".into(), json!([{ "url": artwork }]));
        }
        let mut media = Map::new();
        media.insert("contentId".into(), Json::String(self.url.clone()));
        media.insert("streamType".into(), Json::String("BUFFERED".into()));
        media.insert("contentType".into(), Json::String(self.content_type.into()));
        media.insert("metadata".into(), Json::Object(metadata));
        if let Some(duration) = self.duration {
            media.insert("duration".into(), json!(duration));
        }
        json!({
            "media": Json::Object(media),
            "autoplay": autoplay,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastMediaState {
    Idle,
    Playing,
    Paused,
    Buffering,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CastIdleReason {
    Finished,
    Error,
    Cancelled,
    Interrupted,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CastMediaStatus {
    pub(super) session: i64,
    pub state: CastMediaState,
    pub idle_reason: Option<CastIdleReason>,
    pub position: f64,
    pub(super) content_id: Option<String>,
}

impl CastMediaStatus {
    /// Reads the first entry, or None when nothing is loaded.
    pub(super) fn parse(object: &Map<String, Json>) -> Option<Self> {
        let status = object.get("status")?.as_array()?.first()?.as_object()?;
        let session = status.get("mediaSessionId")?.as_i64()?;
        let state = match status.get("playerState")?.as_str()? {
            "IDLE" => CastMediaState::Idle,
            "PLAYING" => CastMediaState::Playing,
            "PAUSED" => CastMediaState::Paused,
            "BUFFERING" => CastMediaState::Buffering,
            _ => return None,
        };
        let idle_reason = status
            .get("idleReason")
            .and_then(Json::as_str)
            .and_then(|reason| match reason {
                "FINISHED" => Some(CastIdleReason::Finished),
                "ERROR" => Some(CastIdleReason::Error),
                "CANCELLED" => Some(CastIdleReason::Cancelled),
                "INTERRUPTED" => Some(CastIdleReason::Interrupted),
                _ => None,
            });
        // Clamp to one day so hostile/corrupt receiver values never overflow UI integers.
        let position = status
            .get("currentTime")
            .and_then(Json::as_f64)
            .filter(|t| t.is_finite())
            .map_or(0.0, |t| t.clamp(0.0, 86_400.0));
        let content_id = status
            .get("media")
            .and_then(Json::as_object)
            .and_then(|media| media.get("contentId"))
            .and_then(Json::as_str)
            .map(str::to_owned);
        Some(Self {
            session,
            state,
            idle_reason,
            position,
            content_id,
        })
    }
}

/// The receiver's own output volume from 0.0 to 1.0.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CastVolume {
    pub level: f64,
    pub muted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CastApp {
    pub id: String,
    pub session: String,
    pub transport: String,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct CastReceiverStatus {
    pub apps: Vec<CastApp>,
    pub volume: Option<CastVolume>,
}

impl CastReceiverStatus {
    pub(super) fn parse(object: &Map<String, Json>) -> Option<Self> {
        let status = object.get("status")?.as_object()?;
        let apps = status
            .get("applications")
            .and_then(Json::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|entry| {
                        let app = entry.as_object()?;
                        Some(CastApp {
                            id: app.get("appId")?.as_str()?.to_owned(),
                            session: app.get("sessionId")?.as_str()?.to_owned(),
                            transport: app.get("transportId")?.as_str()?.to_owned(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let volume = status
            .get("volume")
            .and_then(Json::as_object)
            .and_then(|vol| {
                let level = vol.get("level")?.as_f64()?.clamp(0.0, 1.0);
                let muted = vol.get("muted").and_then(Json::as_bool).unwrap_or(false);
                Some(CastVolume { level, muted })
            });
        Some(Self { apps, volume })
    }
}

/// Only the first item obeys `playing`; later queued tracks must autoplay as each finishes.
pub(super) fn queue_load_json(
    items: &[CastItem],
    position: f64,
    playing: bool,
) -> Map<String, Json> {
    let list: Vec<Json> = items
        .iter()
        .enumerate()
        .map(|(i, item)| item.json(playing || i > 0))
        .collect();
    let mut map = typed("QUEUE_LOAD");
    map.insert("items".into(), Json::Array(list));
    map.insert("startIndex".into(), json!(0));
    map.insert("repeatMode".into(), Json::String("REPEAT_OFF".into()));
    map.insert("currentTime".into(), json!(position));
    map
}

/// The requestId of a media refusal, or None for any other message.
pub(super) fn refused_request(object: &Map<String, Json>) -> Option<i64> {
    let kind = object.get("type")?.as_str()?;
    if !REFUSALS.contains(&kind) {
        return None;
    }
    object.get("requestId")?.as_i64()
}

/// A message body holding only its `type`.
pub(super) fn typed(kind: &str) -> Map<String, Json> {
    let mut map = Map::new();
    map.insert("type".into(), Json::String(kind.into()));
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ArtistRef;
    use crate::streams::sabr::SabrDetails;

    fn sample_track() -> Track {
        Track {
            id: "aaaaaaaaaaa".into(),
            title: "Song".into(),
            artists: vec![ArtistRef {
                id: None,
                name: "Artist".into(),
            }],
            album: Some(("alb1".into(), "Album".into())),
            duration: Some(200),
            thumb: Some("https://lh3.googleusercontent.com/art=w120-h120".into()),
            ..Default::default()
        }
    }

    fn sample_stream() -> ResolvedStream {
        ResolvedStream {
            url: "https://rr1---sn-x.googlevideo.com/videoplayback?id=1".into(),
            size: 1,
            mime: "audio/webm".into(),
            codec: "Opus".into(),
            bitrate_kbps: 128.0,
            itag: 251,
            ..Default::default()
        }
    }

    #[test]
    fn frames_as_cast_v2_does() {
        let msg = CastMessage::with_source("s", "d", "n", "p");
        let expected: Vec<u8> = vec![
            0, 0, 0, 16, 0x08, 0x00, 0x12, 0x01, 0x73, 0x1A, 0x01, 0x64, 0x22, 0x01, 0x6E, 0x28,
            0x00, 0x32, 0x01, 0x70,
        ];
        assert_eq!(msg.framed(), Some(expected));
        let huge = CastMessage::new("d", "n", "x".repeat(MAX_LENGTH));
        assert_eq!(huge.framed(), None);
    }

    #[test]
    fn reads_back_what_it_frames() {
        let msg = CastMessage::new("web-5", ns::MEDIA, r#"{"type":"PLAY","title":"Café"}"#);
        let framed = msg.framed().expect("small frame");
        let len = CastMessage::length_of_header(&framed[..4]).expect("valid header");
        assert_eq!(len, framed.len() - 4);
        assert_eq!(CastMessage::decode(&framed[4..]), Some(msg.clone()));
        assert_eq!(msg.source, SENDER);
    }

    #[test]
    fn refuses_headers_no_receiver_sends() {
        assert_eq!(CastMessage::length_of_header(&[0, 0, 0, 0]), None);
        assert_eq!(CastMessage::length_of_header(&[0, 1, 0, 1]), None);
        assert_eq!(
            CastMessage::length_of_header(&[0, 1, 0, 0]),
            Some(MAX_LENGTH)
        );
        assert_eq!(CastMessage::length_of_header(&[0, 0, 1]), None);
    }

    #[test]
    fn skips_binary_and_broken_messages() {
        let mut binary = Vec::new();
        proto::push_varint_field(&mut binary, 1, 0);
        proto::push_bytes_field(&mut binary, 2, b"a");
        proto::push_bytes_field(&mut binary, 3, b"b");
        proto::push_bytes_field(&mut binary, 4, b"c");
        proto::push_varint_field(&mut binary, 5, 1);
        proto::push_bytes_field(&mut binary, 7, &[1, 2]);
        assert_eq!(CastMessage::decode(&binary), None);
        assert_eq!(CastMessage::decode(&[0x12, 0x05, 0x61]), None);
    }

    #[test]
    fn reads_media_status() {
        let payload = concat!(
            r#"{"type":"MEDIA_STATUS","requestId":0,"status":[{"mediaSessionId":7,"#,
            r#""playerState":"IDLE","idleReason":"FINISHED","currentTime":201.5,"#,
            r#""currentItemId":3,"media":{"contentId":"https://rr1---sn-x.googlevideo.com/videoplayback?id=1"}}]}"#,
        );
        let obj = CastMessage::new("d", "n", payload)
            .object()
            .expect("valid json");
        let status = CastMediaStatus::parse(&obj).expect("valid status");
        assert_eq!(status.session, 7);
        assert_eq!(status.state, CastMediaState::Idle);
        assert_eq!(status.idle_reason, Some(CastIdleReason::Finished));
        assert_eq!(status.position, 201.5);
        assert_eq!(
            status.content_id.as_deref(),
            Some("https://rr1---sn-x.googlevideo.com/videoplayback?id=1")
        );

        let bare = CastMessage::new(
            "d",
            "n",
            r#"{"status":[{"mediaSessionId":1,"playerState":"PLAYING","currentTime":0}]}"#,
        )
        .object()
        .expect("valid bare json");
        let playing = CastMediaStatus::parse(&bare).expect("valid bare status");
        assert_eq!(playing.state, CastMediaState::Playing);
        assert_eq!(playing.idle_reason, None);
        assert_eq!(playing.content_id, None);

        let empty = CastMessage::new("d", "n", r#"{"status":[]}"#)
            .object()
            .expect("valid empty json");
        assert_eq!(CastMediaStatus::parse(&empty), None);
    }

    #[test]
    fn reads_receiver_status() {
        let payload = concat!(
            r#"{"type":"RECEIVER_STATUS","status":{"applications":["#,
            r#"{"appId":"CC1AD845","sessionId":"s-1","transportId":"web-4","displayName":"Default Media Receiver"},"#,
            r#"{"appId":"E8C28D3C"}],"volume":{"level":0.25,"muted":true}}}"#,
        );
        let obj = CastMessage::new("d", "n", payload)
            .object()
            .expect("valid json");
        let status = CastReceiverStatus::parse(&obj).expect("valid receiver status");
        assert_eq!(
            status.apps,
            vec![CastApp {
                id: "CC1AD845".into(),
                session: "s-1".into(),
                transport: "web-4".into(),
            }]
        );
        assert_eq!(
            status.volume,
            Some(CastVolume {
                level: 0.25,
                muted: true,
            })
        );
    }

    #[test]
    fn casts_only_plain_urls_receivers_play() {
        let track = sample_track();
        let opus = sample_stream();
        let item = CastItem::new(&track, &opus).expect("opus casts");
        let json = item.json(true);
        let media = json["media"].as_object().expect("media object");
        assert_eq!(media["contentType"].as_str(), Some("audio/webm"));
        assert_eq!(media["contentId"].as_str(), Some(opus.url.as_str()));
        assert_eq!(media["duration"].as_f64(), Some(200.0));
        assert_eq!(media["metadata"]["metadataType"].as_i64(), Some(3));
        assert_eq!(media["metadata"]["albumName"].as_str(), Some("Album"));
        let art = media["metadata"]["images"][0]["url"]
            .as_str()
            .expect("resized artwork");
        assert!(art.contains("w720-h720"));
        assert!(http::allowed(art));

        let matching_status = CastMediaStatus {
            session: 1,
            state: CastMediaState::Playing,
            idle_reason: None,
            position: 0.0,
            content_id: Some(opus.url.clone()),
        };
        assert!(item.is_current(&matching_status));

        let mut aac = opus.clone();
        aac.codec = "AAC".into();
        let mp4 = CastItem::new(&track, &aac).expect("aac casts").json(true);
        assert_eq!(mp4["media"]["contentType"].as_str(), Some("audio/mp4"));

        let mut sabr = opus.clone();
        sabr.sabr = Some(Box::new(SabrDetails {
            video_id: track.id.clone(),
            last_modified: 1,
            xtags: None,
            config: Vec::new(),
            duration_ms: 1,
        }));
        assert_eq!(CastItem::new(&track, &sabr), None);

        let mut local = opus.clone();
        local.file = Some(std::path::PathBuf::from(r"C:\song.webm"));
        assert_eq!(CastItem::new(&track, &local), None);

        let mut elsewhere = opus.clone();
        elsewhere.url = "https://example.com/a.webm".into();
        assert_eq!(CastItem::new(&track, &elsewhere), None);

        let mut flac = opus;
        flac.codec = "FLAC".into();
        assert_eq!(CastItem::new(&track, &flac), None);
    }

    #[test]
    fn loads_paused_only_the_first_song() {
        let item = CastItem::new(&sample_track(), &sample_stream()).expect("valid item");
        let autoplay = |playing: bool| -> Vec<Option<bool>> {
            queue_load_json(&[item.clone(), item.clone()], 12.0, playing)["items"]
                .as_array()
                .expect("items array")
                .iter()
                .map(|entry| entry["autoplay"].as_bool())
                .collect()
        };
        assert_eq!(autoplay(false), vec![Some(false), Some(true)]);
        assert_eq!(autoplay(true), vec![Some(true), Some(true)]);

        let load = queue_load_json(&[item], 12.0, true);
        assert_eq!(load["type"].as_str(), Some("QUEUE_LOAD"));
        assert_eq!(load["startIndex"].as_i64(), Some(0));
        assert_eq!(load["repeatMode"].as_str(), Some("REPEAT_OFF"));
        assert_eq!(load["currentTime"].as_f64(), Some(12.0));
    }

    #[test]
    fn reads_refusals_by_request() {
        let refusal = |payload: &str| {
            CastMessage::new("d", "n", payload)
                .object()
                .and_then(|obj| refused_request(&obj))
        };
        assert_eq!(refusal(r#"{"type":"LOAD_FAILED","requestId":4}"#), Some(4));
        assert_eq!(
            refusal(r#"{"type":"LOAD_CANCELLED","requestId":5}"#),
            Some(5)
        );
        assert_eq!(
            refusal(r#"{"type":"INVALID_REQUEST","requestId":6,"reason":"INVALID_COMMAND"}"#),
            Some(6)
        );
        assert_eq!(
            refusal(r#"{"type":"INVALID_PLAYER_STATE","requestId":8}"#),
            Some(8)
        );
        assert_eq!(refusal(r#"{"type":"ERROR","requestId":9}"#), Some(9));
        assert_eq!(
            refusal(r#"{"type":"MEDIA_STATUS","requestId":7,"status":[]}"#),
            None
        );
    }

    #[test]
    fn clamps_media_status_position_and_pre_encodes_static_frames() {
        let parse_pos = |raw: &str| {
            let payload = format!(
                r#"{{"type":"MEDIA_STATUS","status":[{{"mediaSessionId":1,"playerState":"PLAYING","currentTime":{raw}}}]}}"#
            );
            CastMediaStatus::parse(&CastMessage::new("d", "n", payload).object().unwrap())
                .unwrap()
                .position
        };
        assert_eq!(parse_pos("-15.5"), 0.0);
        assert_eq!(parse_pos("999999.0"), 86_400.0);
        assert_eq!(parse_pos("123.5"), 123.5);

        for (frame, ns_expected, kind) in [
            (CastMessage::ping_frame(), ns::HEARTBEAT, "PING"),
            (CastMessage::pong_frame(), ns::HEARTBEAT, "PONG"),
            (CastMessage::connect_frame(), ns::CONNECTION, "CONNECT"),
        ] {
            let decoded = CastMessage::decode(&frame[4..]).expect("valid static frame");
            assert_eq!(decoded.destination, RECEIVER);
            assert_eq!(decoded.namespace, ns_expected);
            assert_eq!(decoded.object().unwrap()["type"], kind);
        }
    }
}
