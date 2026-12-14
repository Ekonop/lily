//! The little of Apple's HLS playlists a motion cover needs: a master's
//! variants, and the one file each variant's segments are byte ranges of,
//! which is the whole clip.

use std::cmp::Reverse;

use url::Url;

/// Compact enough to cut clip bytes while staying sharp in the full player.
const BANDWIDTH_CAP: u32 = 1_200_000;
const METERED_BANDWIDTH_CAP: u32 = 900_000;
const MAX_EDGE: u16 = 720;
const MAX_PREFERRED_FPS: f64 = 35.0;

struct Variant<'a> {
    uri: &'a str,
    /// `AVERAGE-BANDWIDTH` when declared and positive, else peak `BANDWIDTH`.
    bandwidth: u32,
    width: u16,
    height: u16,
    frame_rate: Option<f64>,
    has_audio: bool,
    is_hdr: bool,
}

impl Variant<'_> {
    fn pixels(&self) -> u32 {
        u32::from(self.width) * u32::from(self.height)
    }

    fn long_edge(&self) -> u16 {
        self.width.max(self.height)
    }

    fn high_fps(&self) -> bool {
        self.frame_rate.is_some_and(|fps| fps > MAX_PREFERRED_FPS)
    }

    fn preferred(&self) -> bool {
        !self.is_hdr && !self.has_audio && !self.high_fps()
    }

    fn rank(&self) -> (bool, bool, bool, u32, Reverse<u32>) {
        (
            !self.has_audio,
            !self.is_hdr,
            !self.high_fps(),
            self.pixels(),
            Reverse(self.bandwidth),
        )
    }

    /// Within the size cap first, so the fallback never picks a clip too heavy to decode.
    fn fallback_order(&self) -> (bool, bool, bool, u32, bool) {
        (
            self.long_edge() > MAX_EDGE,
            self.is_hdr,
            self.has_audio,
            self.bandwidth,
            self.high_fps(),
        )
    }
}

/// The single MP4 backing a variant playlist, plus the exclusive end byte when
/// every map and segment carries a valid byte range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaFile {
    pub url: Url,
    pub byte_end: Option<u64>,
}

/// Picks the best H.264 variant (SDR, video-only, `<= 35` fps, within bitrate/720p caps),
/// widening down to the smallest H.264 stream; HEVC is skipped as Windows lacks a decoder.
pub fn variant(master: &str, base: &Url, metered: bool) -> Option<Url> {
    let all = variants(master);
    if all.is_empty() {
        return None;
    }
    // Prefer variants with a video resolution so unlabelled streams never win fallback.
    let sized: Vec<&Variant<'_>> = all.iter().filter(|v| v.width > 0 && v.height > 0).collect();
    let pool: Vec<&Variant<'_>> = if sized.is_empty() {
        all.iter().collect()
    } else {
        sized
    };
    let cap = if metered {
        METERED_BANDWIDTH_CAP
    } else {
        BANDWIDTH_CAP
    };
    let pick = pool
        .iter()
        .copied()
        .filter(|v| v.bandwidth <= cap && v.long_edge() <= MAX_EDGE && v.preferred())
        .max_by_key(|v| v.rank())
        .or_else(|| {
            pool.iter()
                .copied()
                .filter(|v| v.bandwidth <= cap && v.long_edge() <= MAX_EDGE)
                .max_by_key(|v| v.rank())
        })
        .or_else(|| {
            pool.iter()
                .copied()
                .filter(|v| v.bandwidth <= cap && v.preferred())
                .max_by_key(|v| v.rank())
        })
        .or_else(|| {
            pool.iter()
                .copied()
                .filter(|v| v.bandwidth <= cap)
                .max_by_key(|v| v.rank())
        })
        .or_else(|| pool.iter().copied().min_by_key(|v| v.fallback_order()))?;
    base.join(pick.uri).ok()
}

/// The H.264 variants; I-frame playlists, HEVC and audio-only streams are skipped.
fn variants(master: &str) -> Vec<Variant<'_>> {
    let mut variants = Vec::new();
    let mut pending = None;
    for line in lines(master) {
        if let Some(list) = line.strip_prefix("#EXT-X-STREAM-INF:") {
            pending = Some(list);
        } else if !line.starts_with('#')
            && let Some(list) = pending.take()
            && let Some(peak) = attribute(list, "BANDWIDTH")
                .and_then(|b| b.parse::<u32>().ok())
                .filter(|&b| b > 0)
        {
            let codecs: Vec<&str> = attribute(list, "CODECS")
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .collect();
            if !codecs.iter().any(|c| is_h264_codec(c)) {
                continue;
            }
            let bandwidth = attribute(list, "AVERAGE-BANDWIDTH")
                .and_then(|b| b.parse::<u32>().ok())
                .filter(|&b| b > 0)
                .unwrap_or(peak);
            // Narrow types, so a hostile playlist's numbers can't overflow the product.
            let (width, height) = attribute(list, "RESOLUTION")
                .and_then(|r| r.split_once(['x', 'X']))
                .and_then(|(w, h)| Some((w.parse::<u16>().ok()?, h.parse::<u16>().ok()?)))
                .unwrap_or((0, 0));
            let has_audio = codecs.iter().any(|c| is_audio_codec(c));
            let is_hdr = attribute(list, "VIDEO-RANGE")
                .is_some_and(|r| r.eq_ignore_ascii_case("PQ") || r.eq_ignore_ascii_case("HLG"));
            let frame_rate = attribute(list, "FRAME-RATE")
                .and_then(|f| f.parse::<f64>().ok())
                .filter(|f| f.is_finite() && *f > 0.0);
            variants.push(Variant {
                uri: line,
                bandwidth,
                width,
                height,
                frame_rate,
                has_audio,
                is_hdr,
            });
        }
    }
    variants
}

fn starts_with_ascii_ci(text: &str, prefix: &[u8]) -> bool {
    text.as_bytes()
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn is_h264_codec(codec: &str) -> bool {
    starts_with_ascii_ci(codec, b"avc1") || starts_with_ascii_ci(codec, b"avc3")
}

fn is_audio_codec(codec: &str) -> bool {
    starts_with_ascii_ci(codec, b"mp4a")
        || starts_with_ascii_ci(codec, b"ec-3")
        || starts_with_ascii_ci(codec, b"ac-3")
        || starts_with_ascii_ci(codec, b"opus")
        || starts_with_ascii_ci(codec, b"alac")
        || starts_with_ascii_ci(codec, b"flac")
}

/// Resolves the single MP4 named by map and segments plus its exclusive byte end
/// when all ranges are valid; `None` if several files are named.
pub fn media_file(variant: &str, base: &Url) -> Option<MediaFile> {
    let mut file = None;
    let mut pending_range: Option<&str> = None;
    let mut prev_seg_end: Option<u64> = None;
    let mut max_end: u64 = 0;
    let mut all_ranged = true;
    let mut segment_count = 0usize;
    for line in lines(variant) {
        if let Some(list) = line.strip_prefix("#EXT-X-MAP:") {
            let uri = attribute(list, "URI")?;
            if file.is_some_and(|file| file != uri) {
                return None;
            }
            file = Some(uri);
            if let Some(end) = attribute(list, "BYTERANGE").and_then(|r| byte_range_end(r, Some(0)))
            {
                max_end = max_end.max(end);
            } else {
                all_ranged = false;
            }
        } else if let Some(range) = line.strip_prefix("#EXT-X-BYTERANGE:") {
            pending_range = Some(range);
        } else if line.starts_with('#') {
            continue;
        } else {
            if file.is_some_and(|file| file != line) {
                return None;
            }
            file = Some(line);
            segment_count += 1;
            if let Some(end) = pending_range
                .take()
                .and_then(|r| byte_range_end(r, prev_seg_end))
            {
                prev_seg_end = Some(end);
                max_end = max_end.max(end);
            } else {
                all_ranged = false;
                prev_seg_end = None;
            }
        }
    }
    let url = base.join(file?).ok()?;
    let byte_end = (segment_count > 0 && all_ranged && max_end > 0).then_some(max_end);
    Some(MediaFile { url, byte_end })
}

/// Parses `<length>[@<offset>]`, returning `offset + length`, or `None` if malformed.
fn byte_range_end(value: &str, default_offset: Option<u64>) -> Option<u64> {
    let trimmed = value.trim();
    let (len_str, offset) = match trimmed.split_once('@') {
        Some((len_s, off_s)) => (len_s.trim(), off_s.trim().parse::<u64>().ok()?),
        None => (trimmed, default_offset?),
    };
    let length = len_str.parse::<u64>().ok().filter(|&n| n > 0)?;
    offset.checked_add(length)
}

/// Blank lines dropped and edges trimmed, as they name nothing.
fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.split(['\n', '\r'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
}

/// From `KEY=value,KEY="quoted, value"`, split only at commas outside quotes,
/// the quotes dropped.
fn attribute<'a>(list: &'a str, key: &str) -> Option<&'a str> {
    let mut quoted = false;
    let split = move |c: char| {
        quoted ^= c == '"';
        c == ',' && !quoted
    };
    list.split(split).find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        let name = name.trim();
        let value = value.trim();
        let unquoted = value.strip_prefix('"').and_then(|v| v.strip_suffix('"'));
        (name == key).then(|| unquoted.unwrap_or(value))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    const MASTER_URL: &str =
        "https://mvod.itunes.apple.com/itunes-assets/HLSMusic112/v4/14/P524581047_default.m3u8";

    /// Shaped as Apple's: I-frame lines, an average bandwidth before the peak
    /// one, and pairs at one resolution.
    const MASTER: &str = r#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-INDEPENDENT-SEGMENTS


#EXT-X-I-FRAME-STREAM-INF:AVERAGE-BANDWIDTH=692796,_AVG-BANDWIDTH=692796,BANDWIDTH=710556,VIDEO-RANGE=SDR,CODECS="avc1.64001f",RESOLUTION=2048x2732,URI="https://mvod.itunes.apple.com/a/trickPlay.iframe.m3u8"
#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=2140560,_AVG-BANDWIDTH=2140560,BANDWIDTH=2279733,VIDEO-RANGE=SDR,CLOSED-CAPTIONS=NONE,CODECS="avc1.64001f",FRAME-RATE=24.000,RESOLUTION=664x886,STABLE-VARIANT-ID="4368a1c1"
https://mvod.itunes.apple.com/a/avc_664x886.m3u8
#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=2800000,_AVG-BANDWIDTH=2800000,BANDWIDTH=2999000,VIDEO-RANGE=SDR,CLOSED-CAPTIONS=NONE,CODECS="avc1.640028,mp4a.40.2",FRAME-RATE=24.000,RESOLUTION=1078x1438,STABLE-VARIANT-ID="a1"
https://mvod.itunes.apple.com/a/avc_1078x1438.m3u8
#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=2700000,_AVG-BANDWIDTH=2700000,BANDWIDTH=2844954,VIDEO-RANGE=SDR,CLOSED-CAPTIONS=NONE,CODECS="hvc1.2.20000000.L123.B0",FRAME-RATE=24.000,RESOLUTION=1078x1438,STABLE-VARIANT-ID="h2"
https://mvod.itunes.apple.com/a/hvc_1078x1438_more.m3u8
#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=2600000,_AVG-BANDWIDTH=2600000,BANDWIDTH=2829518,VIDEO-RANGE=SDR,CLOSED-CAPTIONS=NONE,CODECS="hvc1.2.20000000.L123.B0",FRAME-RATE=24.000,RESOLUTION=1078x1438,STABLE-VARIANT-ID="h1"
https://mvod.itunes.apple.com/a/hvc_1078x1438.m3u8
#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=2900000,_AVG-BANDWIDTH=2900000,BANDWIDTH=12061404,VIDEO-RANGE=SDR,CLOSED-CAPTIONS=NONE,CODECS="hvc1.2.20000000.H150.B0",FRAME-RATE=24.000,RESOLUTION=2048x2732,STABLE-VARIANT-ID="big"
https://mvod.itunes.apple.com/a/hvc_2048x2732.m3u8
"#;

    fn chosen(text: &str) -> Option<String> {
        variant(text, &url(MASTER_URL), false).map(String::from)
    }

    #[test]
    fn prefers_average_bandwidth_sdr_video_only_35fps_h264_under_1_2_mbps() {
        let playlist = r#"#EXTM3U
#EXT-X-I-FRAME-STREAM-INF:AVERAGE-BANDWIDTH=600000,BANDWIDTH=700000,CODECS="avc1.64001f",RESOLUTION=720x720,URI="https://mvod.itunes.apple.com/a/iframe.m3u8"
#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=1100000,BANDWIDTH=1500000,VIDEO-RANGE=PQ,CODECS="avc1.64001f",FRAME-RATE=24.000,RESOLUTION=720x720
https://mvod.itunes.apple.com/a/avc_720_hdr.m3u8
#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=1100000,BANDWIDTH=1500000,VIDEO-RANGE=SDR,CODECS="avc1.64001f,mp4a.40.2",FRAME-RATE=24.000,RESOLUTION=720x720
https://mvod.itunes.apple.com/a/avc_720_audio.m3u8
#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=1100000,BANDWIDTH=1500000,VIDEO-RANGE=SDR,CODECS="avc1.64001f",FRAME-RATE=60.000,RESOLUTION=720x720
https://mvod.itunes.apple.com/a/avc_720_60fps.m3u8
#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=1050000,BANDWIDTH=1600000,VIDEO-RANGE=SDR,CODECS="avc1.64001f",FRAME-RATE=30.000,RESOLUTION=720x720
https://mvod.itunes.apple.com/a/avc_720_sdr.m3u8
#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=800000,BANDWIDTH=950000,VIDEO-RANGE=SDR,CODECS="avc1.64001f",FRAME-RATE=24.000,RESOLUTION=540x540
https://mvod.itunes.apple.com/a/avc_540_sdr.m3u8
#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=900000,BANDWIDTH=1000000,VIDEO-RANGE=SDR,CODECS="hvc1.2.20000000.L123.B0",FRAME-RATE=24.000,RESOLUTION=720x720
https://mvod.itunes.apple.com/a/hevc_720.m3u8
#EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=1150000,BANDWIDTH=1200000,VIDEO-RANGE=SDR,CODECS="avc1.640028",FRAME-RATE=24.000,RESOLUTION=1080x1080
https://mvod.itunes.apple.com/a/avc_1080_sdr.m3u8
"#;
        // Peak is 1.6M but AVERAGE-BANDWIDTH is 1.05M (under 1.2M cap), SDR, video-only, <=35 fps, <=720p.
        assert_eq!(
            chosen(playlist).as_deref(),
            Some("https://mvod.itunes.apple.com/a/avc_720_sdr.m3u8")
        );
        // Metered drops cap to 900 kbps, selecting the 540p 800 kbps stream instead.
        assert_eq!(
            variant(playlist, &url(MASTER_URL), true)
                .map(String::from)
                .as_deref(),
            Some("https://mvod.itunes.apple.com/a/avc_540_sdr.m3u8")
        );
    }

    #[test]
    fn uses_average_bandwidth_with_peak_fallback_and_ignores_hevc() {
        let all = variants(MASTER);
        assert_eq!(all.len(), 2, "I-frame playlists and HEVC are not variants");
        assert_eq!((all[0].bandwidth, all[0].pixels()), (2_140_560, 664 * 886));
        assert_eq!(
            (all[1].bandwidth, all[1].pixels(), all[1].has_audio),
            (2_800_000, 1078 * 1438, true)
        );
        // Both are above the 1.2 Mbps cap, so fallback picks the smallest H.264 stream.
        assert_eq!(
            chosen(MASTER).as_deref(),
            Some("https://mvod.itunes.apple.com/a/avc_664x886.m3u8")
        );
    }

    #[test]
    fn takes_the_smallest_h264_with_none_under_the_cap() {
        let over = "#EXTM3U\n\
            #EXT-X-STREAM-INF:BANDWIDTH=3500000,CODECS=\"hvc1.2.20000000.H150.B0\",RESOLUTION=1078x1438\n\
            hvc_1078x1438.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=7184476,CODECS=\"avc1.640033\",RESOLUTION=2048x2732\n\
            avc_2048x2732.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=4001233,CODECS=\"avc3.640028\",RESOLUTION=1078x1438\n\
            avc_1078x1438.m3u8\n";
        assert_eq!(
            chosen(over).as_deref(),
            Some(
                "https://mvod.itunes.apple.com/itunes-assets/HLSMusic112/v4/14/avc_1078x1438.m3u8"
            ),
            "relative URIs resolve"
        );
        // Above the bitrate cap, SDR always beats lower-bitrate HDR PQ, and video-only beats audio.
        let hdr_vs_sdr = "#EXTM3U\n\
            #EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=1500000,BANDWIDTH=1800000,VIDEO-RANGE=PQ,CODECS=\"avc1.64001f\",RESOLUTION=720x720\n\
            hdr_small.m3u8\n\
            #EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=1700000,BANDWIDTH=2000000,VIDEO-RANGE=SDR,CODECS=\"avc1.64001f,mp4a.40.2\",RESOLUTION=720x720\n\
            sdr_audio.m3u8\n\
            #EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=2400000,BANDWIDTH=2800000,VIDEO-RANGE=SDR,CODECS=\"avc1.64001f\",RESOLUTION=720x720\n\
            sdr_video_only.m3u8\n";
        assert_eq!(
            chosen(hdr_vs_sdr).as_deref(),
            Some(
                "https://mvod.itunes.apple.com/itunes-assets/HLSMusic112/v4/14/sdr_video_only.m3u8"
            ),
            "SDR video-only beats lower-bitrate HDR PQ and audio-muxed fallback streams"
        );
        let sized = "#EXTM3U\n\
            #EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=1300000,BANDWIDTH=1500000,VIDEO-RANGE=PQ,CODECS=\"avc1.64001f\",RESOLUTION=720x720\n\
            hdr_small.m3u8\n\
            #EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=1500000,BANDWIDTH=1700000,VIDEO-RANGE=SDR,CODECS=\"avc1.640033\",RESOLUTION=2048x2732\n\
            sdr_huge.m3u8\n\
            #EXT-X-STREAM-INF:AVERAGE-BANDWIDTH=2000000,BANDWIDTH=2400000,VIDEO-RANGE=SDR,CODECS=\"avc1.64001f\",RESOLUTION=720x720\n\
            sdr_small.m3u8\n";
        assert_eq!(
            chosen(sized).as_deref(),
            Some("https://mvod.itunes.apple.com/itunes-assets/HLSMusic112/v4/14/sdr_small.m3u8"),
            "within the size cap beats a lower-bitrate huge SDR stream and an HDR one"
        );
        assert_eq!(chosen("#EXTM3U\n"), None);
    }

    #[test]
    fn rejects_hevc_and_audio_only_streams() {
        let rejected = "#EXTM3U\r\n\
            #EXT-X-STREAM-INF:BANDWIDTH=600000,CODECS=\"hvc1.2.20000000.L123.B0\",RESOLUTION=720x720\r\n\
            hvc.m3u8\r\n\
            #EXT-X-STREAM-INF:BANDWIDTH=600000,CODECS=\"hev1.1.6.L93.B0\",RESOLUTION=720x720\r\n\
            hev.m3u8\r\n\
            #EXT-X-STREAM-INF:BANDWIDTH=128000,CODECS=\"mp4a.40.2\"\r\n\
            audio.m3u8\r\n\
            #EXT-X-STREAM-INF:BANDWIDTH=600000,RESOLUTION=720x720\r\n\
            unknown.m3u8\r\n";
        assert_eq!(chosen(rejected), None);
    }

    #[test]
    fn survives_hostile_numbers() {
        let hostile = "#EXT-X-STREAM-INF:BANDWIDTH=99999999999,CODECS=\"avc1\",RESOLUTION=65535x65535\n\
            huge.m3u8\n\
            #EXT-X-STREAM-INF:BANDWIDTH=4294967295,CODECS=\"avc1\",RESOLUTION=65535x65535\n\
            max.m3u8\n";
        assert_eq!(
            chosen(hostile).as_deref(),
            Some("https://mvod.itunes.apple.com/itunes-assets/HLSMusic112/v4/14/max.m3u8")
        );
    }

    #[test]
    fn splits_attributes_only_outside_quotes() {
        let list = r#"CODECS="avc1.640028,mp4a.40.2", RESOLUTION=1078x1438, URI="a.mp4""#;
        assert_eq!(attribute(list, "CODECS"), Some("avc1.640028,mp4a.40.2"));
        assert_eq!(attribute(list, "RESOLUTION"), Some("1078x1438"));
        assert_eq!(attribute(list, "URI"), Some("a.mp4"));
        assert_eq!(attribute(list, "BANDWIDTH"), None);
    }

    const VARIANT_URL: &str = "https://mvod.itunes.apple.com/itunes-assets/HLSMusic112/v4/d3/P524581047_Anull_video_gr565_sdr_1078x1438_-.m3u8";
    const CLIP: &str = "https://mvod.itunes.apple.com/itunes-assets/HLSMusic112/v4/d3/P524581047_Anull_video_gr565_sdr_1078x1438_-.mp4";

    fn file(text: &str) -> Option<(String, Option<u64>)> {
        media_file(text, &url(VARIANT_URL)).map(|m| (m.url.into(), m.byte_end))
    }

    #[test]
    fn parses_ext_x_map_and_segment_byterange() {
        let variant = "#EXTM3U\n\
            #EXT-X-TARGETDURATION:3\n\
            #EXT-X-VERSION:7\n\
            #EXT-X-PLAYLIST-TYPE:VOD\n\
            #EXT-X-MAP:URI=\"P524581047_Anull_video_gr565_sdr_1078x1438_-.mp4\",BYTERANGE=\"985@0\"\n\
            #EXTINF:2.83333,\t\n\
            #EXT-X-BYTERANGE:947221@985\n\
            P524581047_Anull_video_gr565_sdr_1078x1438_-.mp4\n\
            \n\
            #EXTINF:2.87500,\t\n\
            #EXT-X-BYTERANGE:958168\n\
            P524581047_Anull_video_gr565_sdr_1078x1438_-.mp4\n\
            #EXT-X-ENDLIST\n";
        assert_eq!(
            file(variant),
            Some((CLIP.to_owned(), Some(985 + 947_221 + 958_168))),
            "implicit offset continues from the previous segment"
        );
        assert_eq!(
            file("#EXTM3U\n#EXTINF:2.8,\nP524581047_Anull_video_gr565_sdr_1078x1438_-.mp4\n"),
            Some((CLIP.to_owned(), None)),
            "unranged segment drops byte_end"
        );
        assert_eq!(
            file(
                "#EXTM3U\n#EXT-X-MAP:URI=\"seg.mp4\",BYTERANGE=\"100\"\n#EXT-X-BYTERANGE:50\nseg.mp4\n"
            ),
            Some((
                "https://mvod.itunes.apple.com/itunes-assets/HLSMusic112/v4/d3/seg.mp4".to_owned(),
                None
            )),
            "first segment without explicit offset falls back to full download"
        );
        assert_eq!(
            file("#EXTM3U\n#EXTINF:2.8,\nseg1.mp4\n#EXTINF:2.8,\nseg2.mp4\n"),
            None,
            "several files"
        );
        assert_eq!(
            file("#EXTM3U\n#EXT-X-MAP:BYTERANGE=\"985@0\"\nseg.mp4\n"),
            None,
            "a map without a file"
        );
        assert_eq!(file("#EXTM3U\n"), None);
    }
}
