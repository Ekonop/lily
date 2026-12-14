//! Demuxes WebM or MP4 audio with Symphonia and decodes it to interleaved
//! f32 samples: AAC through Symphonia, Opus through libopus.

use super::{
    opus::{self, OpusDecoder},
    stretch::Stretch,
};
use crate::mp4;
use std::io::{Read, Seek, SeekFrom};
use symphonia::core::{
    codecs::audio::{
        AudioCodecParameters, AudioDecoder, AudioDecoderOptions,
        well_known::{
            CODEC_ID_AAC, CODEC_ID_ALAC, CODEC_ID_FLAC, CODEC_ID_OPUS, CODEC_ID_PCM_F64BE_PLANAR,
            CODEC_ID_PCM_S32LE,
        },
    },
    errors::Error as SymphoniaError,
    formats::{FormatOptions, FormatReader, SeekMode, SeekTo, TrackType, probe::Hint},
    io::{MediaSource, MediaSourceStream},
    meta::{MetadataOptions, RawValue},
    units::Time,
};

/// Opus always decodes at 48 kHz.
const OPUS_RATE: u32 = 48_000;
/// Decoded and dropped ahead of an Opus seek's target, as a fresh decoder
/// takes this long to settle (RFC 7845's recommended pre-roll); the WebM
/// reader lands on the frame holding the target, with none.
const OPUS_PRE_ROLL_SECS: f64 = 0.08;

enum Codec {
    Symphonia {
        decoder: Box<dyn AudioDecoder>,
        buf: Vec<f32>,
        /// Real audio as packet timestamps `start..end`, past AAC's priming and
        /// padding, when the file states them; the AAC decoder never trims.
        keep: Option<(u64, u64)>,
    },
    Opus {
        decoder: OpusDecoder,
        buf: Vec<f32>,
        /// Samples still to drop: the encoder delay at the start, or a
        /// seek's pre-roll up to its target.
        pre_skip: usize,
    },
}

pub struct Decoder {
    format: Box<dyn FormatReader>,
    codec: Codec,
    track_id: u32,
    pub rate: u32,
    pub channels: usize,
    pub bit_depth: Option<u32>,
    /// At a speed other than 1, what the decoded sound is stretched by.
    stretch: Option<Stretch>,
}

pub enum Decoded {
    Samples,
    EndOfStream,
}

impl Decoder {
    pub fn open(mut reader: impl MediaSource + 'static, mime: &str) -> Result<Self, String> {
        // Symphonia's MP4 reader ignores edit lists, so read the head first ourselves.
        let edit = if reader.is_seekable() && !mime.contains("webm") {
            let edit = edit_list(&mut reader);
            reader
                .seek(SeekFrom::Start(0))
                .map_err(|e| format!("unreadable stream: {e}"))?;
            edit
        } else {
            None
        };
        let mut hint = Hint::new();
        hint.mime_type(mime.split(';').next().unwrap_or(mime).trim());
        let mss = MediaSourceStream::new(Box::new(reader), Default::default());
        let mut format = symphonia::default::get_probe()
            .probe(
                &hint,
                mss,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(|e| format!("unsupported stream: {e}"))?;

        let track = format
            .default_track(TrackType::Audio)
            .ok_or("stream has no audio track")?;
        let track_id = track.id;
        let (num_frames, delay, padding) = (track.num_frames, track.delay, track.padding);
        let params = track
            .codec_params
            .as_ref()
            .and_then(|p| p.audio())
            .ok_or("stream has no audio parameters")?
            .clone();
        let channels = params
            .channels
            .as_ref()
            .map_or(2, |c| c.count())
            .clamp(1, 2);

        let (codec, rate, bit_depth) = if params.codec == CODEC_ID_OPUS {
            let decoder = OpusDecoder::new(OPUS_RATE, channels)?;
            let pre_skip = params
                .extra_data
                .as_deref()
                .and_then(opus_pre_skip)
                .unwrap_or(0);
            let codec = Codec::Opus {
                decoder,
                buf: Vec::new(),
                pre_skip,
            };
            (codec, OPUS_RATE, None)
        } else {
            let decoder = symphonia::default::get_codecs()
                .make_audio_decoder(&params, &AudioDecoderOptions::default())
                .map_err(|e| format!("unsupported codec: {e}"))?;
            let rate = params.sample_rate.ok_or("stream has no sample rate")?;
            // A file's own rate sizes buffers, so a crafted one could ask for gigabytes.
            if !(8_000..=384_000).contains(&rate) {
                return Err(format!("unsupported sample rate: {rate} Hz"));
            }
            // Only AAC: MP3 and Vorbis decoders trim themselves. `num_frames` is
            // only set when timestamps count frames, as the edit's timescale must.
            let keep = (params.codec == CODEC_ID_AAC)
                .then(|| {
                    let stated = delay
                        .zip(padding)
                        .map(|(d, p)| (u64::from(d), u64::from(p)));
                    num_frames
                        .and_then(|total| {
                            stated
                                .or_else(|| itunes_gap(&mut *format, total))
                                .and_then(|(delay, padding)| real_span(delay, padding, total))
                        })
                        .or_else(|| {
                            edit.filter(|e| e.track == track_id && e.timescale == rate)?
                                .span(num_frames)
                        })
                })
                .flatten();
            let bit_depth = lossless_bit_depth(decoder.codec_params());
            (
                Codec::Symphonia {
                    decoder,
                    buf: Vec::new(),
                    keep,
                },
                rate,
                bit_depth,
            )
        };

        Ok(Self {
            format,
            codec,
            track_id,
            rate,
            channels,
            bit_depth,
            stretch: None,
        })
    }

    /// Plays at `speed` keeping the pitch, from what is decoded next.
    pub fn set_speed(&mut self, speed: f64) {
        self.stretch = (speed != 1.0).then(|| Stretch::new(speed, self.rate, self.channels));
    }

    /// Appends the next packet's sound to `out`, stretched to the speed, so
    /// there may be none yet; the stretch's last comes with `EndOfStream`.
    pub fn decode_next(&mut self, out: &mut Vec<f32>) -> Result<Decoded, String> {
        let Some(mut stretch) = self.stretch.take() else {
            return self.decode_packet(out);
        };
        let decoded = self.decode_packet(stretch.input());
        match decoded {
            Ok(Decoded::Samples) => stretch.run(out),
            Ok(Decoded::EndOfStream) => stretch.flush(out),
            Err(_) => {}
        }
        self.stretch = Some(stretch);
        decoded
    }

    fn decode_packet(&mut self, out: &mut Vec<f32>) -> Result<Decoded, String> {
        loop {
            let packet = match self.format.next_packet() {
                Ok(Some(packet)) => packet,
                Ok(None) => return Ok(Decoded::EndOfStream),
                Err(SymphoniaError::IoError(e))
                    if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    return Ok(Decoded::EndOfStream);
                }
                Err(e) => return Err(format!("demux failed: {e}")),
            };
            if packet.track_id != self.track_id {
                continue;
            }
            match &mut self.codec {
                Codec::Symphonia { decoder, buf, keep } => match decoder.decode(&packet) {
                    Ok(decoded) => {
                        let frames = decoded.frames();
                        let channels = decoded.spec().channels().count().max(1);
                        // A packet that decodes to other than its stated length stays whole.
                        let (from, to) = keep
                            .filter(|_| frames as u64 == packet.dur.get())
                            .map_or((0, frames), |(start, end)| {
                                kept(packet.pts.get(), frames, start, end)
                            });
                        if from < to {
                            if channels == self.channels {
                                let old_len = out.len();
                                out.resize(old_len + (to - from) * channels, 0.0);
                                decoded
                                    .slice(from..to)
                                    .copy_to_slice_interleaved::<f32, _>(&mut out[old_len..]);
                            } else {
                                decoded.slice(from..to).copy_to_vec_interleaved::<f32>(buf);
                                push_channels(out, buf, channels, self.channels);
                            }
                        }
                    }
                    Err(SymphoniaError::DecodeError(e)) => {
                        log::debug!("skipped undecodable packet: {e}");
                        continue;
                    }
                    Err(e) => return Err(format!("decode failed: {e}")),
                },
                Codec::Opus {
                    decoder,
                    buf,
                    pre_skip,
                } => {
                    // End padding (Ogg's, or WebM's via the patched demuxer), in
                    // 48 kHz frames like every Opus length.
                    let trim_end = packet.trim_end.get() as usize;
                    if *pre_skip == 0 {
                        if let Err(e) = decoder.decode_into(&packet.data, out, trim_end) {
                            log::debug!("skipped undecodable Opus packet: {e}");
                            continue;
                        }
                    } else {
                        if buf.is_empty() {
                            buf.resize(opus::MAX_FRAME * self.channels, 0.0);
                        }
                        match decoder.decode(&packet.data, buf) {
                            Ok(frames) => {
                                let skip = (*pre_skip).min(frames);
                                *pre_skip -= skip;
                                let end = frames.saturating_sub(trim_end).max(skip);
                                out.extend_from_slice(
                                    &buf[skip * self.channels..end * self.channels],
                                );
                            }
                            Err(e) => {
                                log::debug!("skipped undecodable Opus packet: {e}");
                                continue;
                            }
                        }
                    }
                }
            }
            return Ok(Decoded::Samples);
        }
    }

    /// Seeks to `secs` and returns the position actually reached.
    pub fn seek(&mut self, secs: f64) -> Result<f64, String> {
        let secs = secs.max(0.0);
        // Trimmed priming moves song time this far behind the file's timestamps.
        let lead = match self.codec {
            Codec::Symphonia {
                keep: Some((start, _)),
                ..
            } => start as f64 / f64::from(self.rate),
            _ => 0.0,
        };
        let target = match self.codec {
            Codec::Opus { .. } => (secs - OPUS_PRE_ROLL_SECS).max(0.0),
            Codec::Symphonia { .. } => secs + lead,
        };
        let time = Time::try_from_secs_f64(target).ok_or("invalid seek time")?;
        let seeked = self
            .format
            .seek(
                SeekMode::Coarse,
                SeekTo::Time {
                    time,
                    track_id: Some(self.track_id),
                },
            )
            .map_err(|e| format!("seek failed: {e}"))?;
        let reached = self
            .format
            .tracks()
            .iter()
            .find(|t| t.id == self.track_id)
            .and_then(|t| t.time_base)
            .and_then(|tb| tb.calc_time(seeked.actual_ts))
            .map_or(target, |t| t.as_secs_f64());
        if let Some(stretch) = &mut self.stretch {
            stretch.reset();
        }
        match &mut self.codec {
            Codec::Symphonia { decoder, .. } => {
                decoder.reset();
                Ok((reached - lead).max(0.0))
            }
            Codec::Opus {
                decoder, pre_skip, ..
            } => {
                decoder.reset()?;
                // Up to the target, which near the start drops the encoder
                // delay too, as the first frame's time is before zero.
                *pre_skip = ((secs - reached).max(0.0) * f64::from(OPUS_RATE)).round() as usize;
                Ok(secs.max(reached))
            }
        }
    }
}

fn opus_pre_skip(head: &[u8]) -> Option<usize> {
    if head.len() < 12 || &head[..8] != b"OpusHead" {
        return None;
    }
    Some(u16::from_le_bytes([head[10], head[11]]) as usize)
}

/// Lossless codecs only, as MKV can tag lossy tracks with a BitDepth too.
fn lossless_bit_depth(params: &AudioCodecParameters) -> Option<u32> {
    let bits = params.bits_per_sample.filter(|&b| b > 0);
    match params.codec {
        CODEC_ID_FLAC => bits,
        CODEC_ID_ALAC => bits.or_else(|| alac_bit_depth(params.extra_data.as_deref()?)),
        codec if (CODEC_ID_PCM_S32LE..=CODEC_ID_PCM_F64BE_PLANAR).contains(&codec) => bits,
        _ => None,
    }
}

/// Reads the bit depth from the ALAC magic cookie, which Symphonia skips.
fn alac_bit_depth(mut cookie: &[u8]) -> Option<u32> {
    if cookie.len() >= 24 && &cookie[4..8] == b"frma" {
        cookie = &cookie[12..];
    }
    if cookie.len() >= 24 && &cookie[4..8] == b"alac" {
        cookie = &cookie[12..];
    }
    if !matches!(cookie.len(), 24 | 48) {
        return None;
    }
    let bits = u32::from(cookie[5]);
    (1..=32).contains(&bits).then_some(bits)
}

/// `start..end` past `delay` priming and `padding` frames of `total`, if that leaves any.
fn real_span(delay: u64, padding: u64, total: u64) -> Option<(u64, u64)> {
    let end = total.checked_sub(padding)?;
    (delay < end).then_some((delay, end))
}

/// iTunes' gapless tag (`iTunSMPB`: delay, padding and length in hex), trusted only
/// when its three parts add up to the track's length.
fn itunes_gap(format: &mut dyn FormatReader, total: u64) -> Option<(u64, u64)> {
    let mut metadata = format.metadata();
    loop {
        let smpb = metadata.current().and_then(|revision| {
            (revision.media.tags.iter())
                .chain(revision.per_track.iter().flat_map(|t| &t.metadata.tags))
                .find_map(|tag| match &tag.raw.value {
                    RawValue::String(s) if tag.raw.key.ends_with(":iTunSMPB") => Some(s.clone()),
                    _ => None,
                })
        });
        if let Some(smpb) = smpb {
            return parse_smpb(&smpb, total);
        }
        metadata.pop()?;
    }
}

fn parse_smpb(smpb: &str, total: u64) -> Option<(u64, u64)> {
    let mut fields = smpb
        .split_whitespace()
        .skip(1)
        .map(|f| u64::from_str_radix(f, 16).ok());
    let (delay, padding, length) = (fields.next()??, fields.next()??, fields.next()??);
    (delay.checked_add(padding)?.checked_add(length)? == total).then_some((delay, padding))
}

/// An MP4 track's edit: where its real audio starts and, if stated, how long
/// it runs, in the track's own timescale.
#[derive(Debug, PartialEq)]
struct Edit {
    track: u32,
    timescale: u32,
    start: u64,
    length: Option<u64>,
}

impl Edit {
    /// As packet timestamps `start..end`, cut to the track's `total` frames when known.
    fn span(&self, total: Option<u64>) -> Option<(u64, u64)> {
        let end = self
            .length
            .map_or(u64::MAX, |l| self.start.saturating_add(l));
        let end = total.map_or(end, |t| end.min(t));
        (self.start < end).then_some((self.start, end))
    }
}

/// The first track's edit from an MP4's head, stopping at its media so this
/// never reads further than the demuxer is about to anyway.
fn edit_list(r: &mut (impl Read + Seek)) -> Option<Edit> {
    let (kind, _, mut end) = mp4::next_box(r, 0, u64::MAX)?;
    if kind != *b"ftyp" {
        return None;
    }
    let mut found = None;
    for _ in 0..mp4::MAX_BOXES {
        let (kind, body, box_end) = mp4::next_box(r, end, u64::MAX)?;
        match &kind {
            b"moov" => {
                found = Some((body, box_end));
                break;
            }
            b"mdat" | b"moof" => return None,
            _ => end = box_end,
        }
    }
    let (mut at, moov) = found?;
    let (mut movie_scale, mut trak) = (None, None);
    for _ in 0..mp4::MAX_BOXES {
        let Some((kind, body, end)) = mp4::next_box(r, at, moov) else {
            break;
        };
        match &kind {
            b"mvhd" => movie_scale = after_times(&leaf(r, end)?),
            b"trak" if trak.is_none() => trak = track_edit(r, body, end),
            _ => {}
        }
        at = end;
    }
    let (track, timescale, start, duration) = trak?;
    // A zero duration runs to the end, as fragmented files tend to say.
    let length = match duration {
        0 => None,
        d => {
            let movie = u128::from(movie_scale.filter(|&s| s > 0)?);
            let scaled = (u128::from(d) * u128::from(timescale) + movie / 2) / movie;
            Some(u64::try_from(scaled).ok()?)
        }
    };
    Some(Edit {
        track,
        timescale,
        start,
        length,
    })
}

/// A trak's id, media timescale and single real edit (start, movie-time duration).
fn track_edit(r: &mut (impl Read + Seek), mut at: u64, end: u64) -> Option<(u32, u32, u64, u64)> {
    let (mut id, mut timescale, mut edit) = (None, None, None);
    for _ in 0..mp4::MAX_BOXES {
        let Some((kind, body, child)) = mp4::next_box(r, at, end) else {
            break;
        };
        let found = |r: &mut _, kind| mp4::find_child(r, body, child, kind).map(|(_, end)| end);
        match &kind {
            b"tkhd" => id = after_times(&leaf(r, child)?),
            b"edts" => edit = found(r, *b"elst").and_then(|e| first_edit(&leaf(r, e)?)),
            b"mdia" => timescale = found(r, *b"mdhd").and_then(|e| after_times(&leaf(r, e)?)),
            _ => {}
        }
        at = child;
    }
    let (start, duration) = edit?;
    Some((id?, timescale?, start, duration))
}

/// A small box's body up to `end`; none past 4 KB, far more than a header box needs.
fn leaf(r: &mut (impl Read + Seek), end: u64) -> Option<Vec<u8>> {
    let len = end.checked_sub(r.stream_position().ok()?)?;
    let mut body = vec![0; usize::try_from(len).ok().filter(|&n| n <= 4_096)?];
    r.read_exact(&mut body).ok()?;
    Some(body)
}

fn be<const N: usize>(b: &[u8], at: usize) -> Option<[u8; N]> {
    b.get(at..at.checked_add(N)?)?.try_into().ok()
}

/// The u32 after a full box's creation and modification times: mvhd's and
/// mdhd's timescale, or tkhd's track id.
fn after_times(b: &[u8]) -> Option<u32> {
    let at = if *b.first()? == 1 { 20 } else { 12 };
    Some(u32::from_be_bytes(be(b, at)?))
}

/// An elst's one real edit as (media start, movie-time duration), past any
/// empty ones; none for several, or a rate other than 1, which aren't a trim.
fn first_edit(b: &[u8]) -> Option<(u64, u64)> {
    let wide = *b.first()? == 1;
    let size = if wide { 20 } else { 12 };
    let count = u32::from_be_bytes(be(b, 4)?) as usize;
    let mut found = None;
    for i in 0..count {
        let entry = b.get(8 + i * size..8 + (i + 1) * size)?;
        let (duration, time) = if wide {
            (
                u64::from_be_bytes(be(entry, 0)?),
                i64::from_be_bytes(be(entry, 8)?),
            )
        } else {
            let duration = u32::from_be_bytes(be(entry, 0)?);
            (
                u64::from(duration),
                i64::from(i32::from_be_bytes(be(entry, 4)?)),
            )
        };
        if time == -1 {
            continue;
        }
        if found.is_some() || entry[size - 4..] != [0, 1, 0, 0] {
            return None;
        }
        found = Some((u64::try_from(time).ok()?, duration));
    }
    found
}

/// The frames of a packet at `pts` that fall inside `start..end`.
fn kept(pts: i64, frames: usize, start: u64, end: u64) -> (usize, usize) {
    let at = |edge: u64| (i128::from(edge) - i128::from(pts)).clamp(0, frames as i128) as usize;
    let from = at(start);
    (from, at(end).max(from))
}

/// Appends `samples` (interleaved, `from` channels) as `to` channels.
fn push_channels(out: &mut Vec<f32>, samples: &[f32], from: usize, to: usize) {
    if from == to {
        out.extend_from_slice(samples);
        return;
    }
    let from = from.max(1);
    let frames = samples.len() / from;
    out.reserve(frames * if to == 1 { 1 } else { 2 });
    match to {
        1 => {
            let inv = 1.0 / from as f32;
            for frame in samples.chunks_exact(from) {
                out.push(frame.iter().sum::<f32>() * inv);
            }
        }
        2 if from == 1 => {
            for &s in samples {
                out.extend_from_slice(&[s, s]);
            }
        }
        _ => {
            for frame in samples.chunks_exact(from) {
                let left = frame[0];
                let right = *frame.get(1).unwrap_or(&left);
                out.extend_from_slice(&[left, right]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4::mp4_box;

    #[test]
    fn reads_opus_pre_skip() {
        let mut head = b"OpusHead".to_vec();
        head.extend_from_slice(&[1, 2, 0x38, 0x01, 0x80, 0xBB, 0, 0, 0, 0, 0]);
        assert_eq!(opus_pre_skip(&head), Some(312));
        assert_eq!(opus_pre_skip(b"OpusTags"), None);
    }

    #[test]
    fn trims_only_stated_aac_priming_and_padding() {
        // 2112 priming, 448 padding, 4_141_046 real frames, as iTunes writes it.
        let smpb = " 00000000 00000840 000001C0 00000000003F2FF6 00000000 00000000";
        let total = 2_112 + 448 + 4_141_046;
        assert_eq!(parse_smpb(smpb, total), Some((2_112, 448)));
        // Parts that don't add up to the track, or no tag at all, trim nothing.
        assert_eq!(parse_smpb(smpb, total + 1024), None);
        assert_eq!(parse_smpb(" 00000000 00000840", total), None);
        assert_eq!(real_span(2_112, 448, total), Some((2_112, total - 448)));
        assert_eq!(real_span(10, 10, 20), None);

        // Packets at 0, 1024, 2048 and the last, trimmed to 2112..end.
        let end = total - 448;
        assert_eq!(kept(0, 1_024, 2_112, end), (1_024, 1_024));
        assert_eq!(kept(1_024, 1_024, 2_112, end), (1_024, 1_024));
        assert_eq!(kept(2_048, 1_024, 2_112, end), (64, 1_024));
        assert_eq!(kept(4_096, 1_024, 2_112, end), (0, 1_024));
        let last = (total - 1_024) as i64;
        assert_eq!(kept(last, 1_024, 2_112, end), (0, 1_024 - 448));
    }

    /// A full box's version and flags, then its creation and modification
    /// times, then `value` (a timescale or track id).
    fn timed(kind: &[u8; 4], wide: bool, value: u32) -> Vec<u8> {
        let mut body = vec![u8::from(wide), 0, 0, 0];
        body.resize(if wide { 20 } else { 12 }, 0);
        body.extend_from_slice(&value.to_be_bytes());
        body.extend_from_slice(&[0; 8]);
        mp4_box(kind, &body)
    }

    fn elst(wide: bool, edits: &[(u64, i64, u16)]) -> Vec<u8> {
        let mut body = vec![u8::from(wide), 0, 0, 0];
        body.extend_from_slice(&(edits.len() as u32).to_be_bytes());
        for &(duration, time, rate) in edits {
            if wide {
                body.extend_from_slice(&duration.to_be_bytes());
                body.extend_from_slice(&time.to_be_bytes());
            } else {
                body.extend_from_slice(&(duration as u32).to_be_bytes());
                body.extend_from_slice(&(time as i32).to_be_bytes());
            }
            body.extend_from_slice(&rate.to_be_bytes());
            body.extend_from_slice(&[0, 0]);
        }
        mp4_box(b"elst", &body)
    }

    fn mp4(wide: bool, edits: &[(u64, i64, u16)]) -> Vec<u8> {
        let mdia = mp4_box(b"mdia", &timed(b"mdhd", wide, 44_100));
        let trak = [
            timed(b"tkhd", wide, 1),
            mp4_box(b"edts", &elst(wide, edits)),
            mdia,
        ]
        .concat();
        let moov = [timed(b"mvhd", wide, 1_000), mp4_box(b"trak", &trak)].concat();
        [
            mp4_box(b"ftyp", b"M4A \0\0\0\0"),
            mp4_box(b"moov", &moov),
            mp4_box(b"mdat", &[0; 16]),
        ]
        .concat()
    }

    fn read_edit(bytes: &[u8]) -> Option<Edit> {
        edit_list(&mut std::io::Cursor::new(bytes))
    }

    #[test]
    fn reads_an_mp4_edit_list() {
        // An empty edit, then 2 s of audio past 2112 frames of priming.
        let edits = [(500, -1, 1), (2_000, 2_112, 1)];
        let want = Edit {
            track: 1,
            timescale: 44_100,
            start: 2_112,
            length: Some(88_200),
        };
        assert_eq!(read_edit(&mp4(false, &edits)), Some(want));
        let wide = read_edit(&mp4(true, &[(0, 1_024, 1)])).unwrap();
        assert_eq!((wide.start, wide.length), (1_024, None), "runs to the end");

        // Two real edits or a changed rate aren't a trim; neither is a moov after the media.
        assert_eq!(read_edit(&mp4(false, &[(9, 0, 1), (9, 9, 1)])), None);
        assert_eq!(read_edit(&mp4(false, &[(9, 0, 2)])), None);
        let bytes = mp4(false, &edits);
        let moov_at = 16;
        let late = [
            &bytes[..moov_at],
            &bytes[bytes.len() - 24..],
            &bytes[moov_at..bytes.len() - 24],
        ];
        assert_eq!(read_edit(&late.concat()), None);
        assert_eq!(read_edit(b"\x1aE\xdf\xa3 webm and more"), None);

        // Cut anywhere, it reads nothing rather than panicking.
        for len in 0..bytes.len() - 24 {
            assert_eq!(read_edit(&bytes[..len]), None, "cut at {len}");
        }

        // Tiny boxes before the moov: a few are walked past, a flood isn't.
        let flooded = |n| {
            let free = mp4_box(b"free", &[]).repeat(n);
            [&bytes[..moov_at], &free, &bytes[moov_at..]].concat()
        };
        assert!(read_edit(&flooded(8)).is_some());
        assert_eq!(read_edit(&flooded(mp4::MAX_BOXES)), None);
    }

    #[test]
    fn spans_an_edit_in_packet_time() {
        let edit = |length| Edit {
            track: 1,
            timescale: 44_100,
            start: 2_112,
            length,
        };
        assert_eq!(edit(Some(1_000)).span(Some(10_000)), Some((2_112, 3_112)));
        assert_eq!(edit(Some(9_000)).span(Some(10_000)), Some((2_112, 10_000)));
        assert_eq!(edit(None).span(None), Some((2_112, u64::MAX)));
        assert_eq!(edit(None).span(Some(2_112)), None);
    }

    #[test]
    fn a_damaged_flac_frame_loses_only_itself() {
        use crate::local::tests::{FLAC_BLOCK, FLAC_FRAME, FLAC_HEAD, flac};
        let samples: Vec<i16> = (0..4 * FLAC_BLOCK).map(|i| (i % 200) as i16).collect();
        let mut bytes = flac(&samples, &[]);
        // A sample in the second frame's body.
        bytes[FLAC_HEAD + FLAC_FRAME + 100] ^= 0x01;
        let mut decoder = Decoder::open(std::io::Cursor::new(bytes), "audio/flac").unwrap();
        let mut out = Vec::new();
        while let Decoded::Samples = decoder.decode_next(&mut out).unwrap() {}
        let heard: Vec<i16> = out.iter().map(|s| (s * 32_768.0).round() as i16).collect();
        // Only the damaged frame is lost, and those either side play as they were.
        let (before, after) = samples.split_at(2 * FLAC_BLOCK);
        assert_eq!(heard, [&before[..FLAC_BLOCK], after].concat());
    }

    /// An EBML element, its size always 8 bytes long.
    fn ebml(id: u32, body: &[u8]) -> Vec<u8> {
        let id = id.to_be_bytes();
        let mut out = id[id.iter().position(|&b| b != 0).unwrap_or(3)..].to_vec();
        out.push(1);
        out.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
        out.extend_from_slice(body);
        out
    }

    fn ebml_uint(id: u32, value: u64) -> Vec<u8> {
        ebml(id, &value.to_be_bytes())
    }

    /// Mono WebM Opus in one-second clusters of empty 20 ms packets, cued
    /// ahead of them as YouTube's are.
    fn webm_opus(secs: u64) -> Vec<u8> {
        let mut head = b"OpusHead".to_vec();
        head.extend_from_slice(&[1, 1, 0, 0, 0x80, 0xBB, 0, 0, 0, 0, 0]);
        let audio = [ebml(0xB5, &48_000f64.to_be_bytes()), ebml_uint(0x9F, 1)].concat();
        let entry = [
            ebml_uint(0xD7, 1),
            ebml_uint(0x73C5, 1),
            ebml_uint(0x83, 2),
            ebml(0x86, b"A_OPUS"),
            ebml(0x63A2, &head),
            ebml_uint(0x23E383, 20_000_000),
            ebml(0xE1, &audio),
        ]
        .concat();
        let info = [ebml(0x4D80, b"lily"), ebml(0x5741, b"lily")].concat();
        let lead = [
            ebml(0x1549A966, &info),
            ebml(0x1654AE6B, &ebml(0xAE, &entry)),
        ]
        .concat();
        let clusters: Vec<Vec<u8>> = (0..secs)
            .map(|s| {
                let mut body = ebml_uint(0xE7, s * 1_000);
                for at in (0..1_000i16).step_by(20) {
                    // Track 1, its time in the cluster, a keyframe, then a TOC-only packet.
                    let block = [&[0x81][..], &at.to_be_bytes(), &[0x80, 0xF8]].concat();
                    body.extend(ebml(0xA3, &block));
                }
                ebml(0x1F43B675, &body)
            })
            .collect();
        let cues = |at: &[u64]| {
            let points = at.iter().zip(0..).flat_map(|(&pos, s): (_, u64)| {
                let place = [ebml_uint(0xF7, 1), ebml_uint(0xF1, pos)].concat();
                ebml(
                    0xBB,
                    &[ebml_uint(0xB3, s * 1_000), ebml(0xB7, &place)].concat(),
                )
            });
            ebml(0x1C53BB6B, &points.collect::<Vec<_>>())
        };
        // Fixed-length sizes keep the cues as long whatever they point at.
        let mut at = (lead.len() + cues(&vec![0; clusters.len()]).len()) as u64;
        let positions: Vec<u64> = clusters
            .iter()
            .map(|c| {
                at += c.len() as u64;
                at - c.len() as u64
            })
            .collect();
        let segment = [lead, cues(&positions), clusters.concat()].concat();
        [
            ebml(0x1A45DFA3, &ebml(0x4282, b"webm")),
            ebml(0x18538067, &segment),
        ]
        .concat()
    }

    #[test]
    fn seeks_back_after_reading_a_webm_to_its_end() {
        let mut decoder = Decoder::open(std::io::Cursor::new(webm_opus(4)), "audio/webm").unwrap();
        let mut out = Vec::new();
        while let Decoded::Samples = decoder.decode_next(&mut out).unwrap() {}
        assert!(out.len() > 3 * 48_000, "decoded only {}", out.len());
        for secs in [1.5, 3.2, 0.5] {
            let reached = decoder.seek(secs).unwrap();
            assert!((reached - secs).abs() < 0.03, "{secs} reached {reached}");
            out.clear();
            assert!(matches!(
                decoder.decode_next(&mut out),
                Ok(Decoded::Samples)
            ));
            while let Decoded::Samples = decoder.decode_next(&mut out).unwrap() {}
        }
    }

    #[test]
    fn remaps_channels() {
        let mut out = Vec::new();
        push_channels(&mut out, &[0.5, 1.0], 1, 2);
        assert_eq!(out, [0.5, 0.5, 1.0, 1.0]);

        out.clear();
        push_channels(&mut out, &[0.2, 0.4, 0.6, 0.8], 2, 1);
        assert!((out[0] - 0.3).abs() < 1e-6 && (out[1] - 0.7).abs() < 1e-6);
    }

    // build a minimal PCM WAV container with the requested bit depth
    fn wav_pcm(bits: u16, frames: usize) -> Vec<u8> {
        let rate = 44_100u32;
        let channels = 2u16;
        let block_align = channels * (bits / 8);
        let data_len = frames * usize::from(block_align);
        let mut wav = b"RIFF".to_vec();
        wav.extend((36 + data_len as u32).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16u32.to_le_bytes());
        wav.extend(1u16.to_le_bytes());
        wav.extend(channels.to_le_bytes());
        wav.extend(rate.to_le_bytes());
        wav.extend((rate * u32::from(block_align)).to_le_bytes());
        wav.extend(block_align.to_le_bytes());
        wav.extend(bits.to_le_bytes());
        wav.extend(b"data");
        wav.extend((data_len as u32).to_le_bytes());
        wav.resize(wav.len() + data_len, 0);
        wav
    }

    #[test]
    fn reports_bit_depth_for_lossless_streams_only() {
        use crate::local::tests::{FLAC_BLOCK, flac};
        let samples = vec![0i16; FLAC_BLOCK];
        let flac_dec =
            Decoder::open(std::io::Cursor::new(flac(&samples, &[])), "audio/flac").unwrap();
        assert_eq!(flac_dec.bit_depth, Some(16));

        let mut wav16 = Decoder::open(std::io::Cursor::new(wav_pcm(16, 64)), "audio/wav").unwrap();
        assert_eq!(wav16.bit_depth, Some(16));
        let mut out = Vec::new();
        assert!(matches!(wav16.decode_next(&mut out), Ok(Decoded::Samples)));

        let mut wav24 = Decoder::open(std::io::Cursor::new(wav_pcm(24, 64)), "audio/wav").unwrap();
        assert_eq!(wav24.bit_depth, Some(24));
        out.clear();
        assert!(matches!(wav24.decode_next(&mut out), Ok(Decoded::Samples)));

        let opus = Decoder::open(std::io::Cursor::new(webm_opus(1)), "audio/webm").unwrap();
        assert_eq!(opus.bit_depth, None);
    }

    #[test]
    fn parses_alac_magic_cookie_bit_depths() {
        let frma = [0, 0, 0, 12, b'f', b'r', b'm', b'a', b'a', b'l', b'a', b'c'];
        let alac = [0, 0, 0, 36, b'a', b'l', b'a', b'c', 0, 0, 0, 0];

        for bits in [16u8, 20, 24] {
            let mut raw24 = [0u8; 24];
            raw24[5] = bits;
            assert_eq!(alac_bit_depth(&raw24), Some(u32::from(bits)));

            let mut raw48 = [0u8; 48];
            raw48[5] = bits;
            assert_eq!(alac_bit_depth(&raw48), Some(u32::from(bits)));

            let prefixed24 = [&frma[..], &alac[..], &raw24[..]].concat();
            assert_eq!(alac_bit_depth(&prefixed24), Some(u32::from(bits)));

            let prefixed48 = [&frma[..], &alac[..], &raw48[..]].concat();
            assert_eq!(alac_bit_depth(&prefixed48), Some(u32::from(bits)));

            let alac_only = [&alac[..], &raw24[..]].concat();
            assert_eq!(alac_bit_depth(&alac_only), Some(u32::from(bits)));
        }

        // reject out-of-range bit depths and truncated cookies
        for bad in [0u8, 33] {
            let mut raw24 = [0u8; 24];
            raw24[5] = bad;
            assert_eq!(alac_bit_depth(&raw24), None);
            assert_eq!(
                alac_bit_depth(&[&frma[..], &alac[..], &raw24[..]].concat()),
                None
            );
        }
        assert_eq!(alac_bit_depth(&[]), None);
        assert_eq!(alac_bit_depth(&[0; 23]), None);
        assert_eq!(alac_bit_depth(&[0; 25]), None);
        assert_eq!(alac_bit_depth(&[0; 47]), None);
        assert_eq!(alac_bit_depth(&[&frma[..], &[0u8; 12][..]].concat()), None);
        assert_eq!(
            alac_bit_depth(&[&frma[..], &alac[..], &[0u8; 23][..]].concat()),
            None
        );
    }

    #[test]
    fn lossless_bit_depth_blocks_lossy_and_companded_codecs() {
        use symphonia::core::codecs::audio::well_known::{
            CODEC_ID_MP3, CODEC_ID_PCM_ALAW, CODEC_ID_PCM_MULAW, CODEC_ID_PCM_S16LE,
            CODEC_ID_VORBIS,
        };

        // MKV can carry BitDepth on lossy tracks, so lossy and companded codecs must stay None
        for codec in [
            CODEC_ID_OPUS,
            CODEC_ID_AAC,
            CODEC_ID_MP3,
            CODEC_ID_VORBIS,
            CODEC_ID_PCM_ALAW,
            CODEC_ID_PCM_MULAW,
        ] {
            let mut params = AudioCodecParameters::new();
            params.for_codec(codec).with_bits_per_sample(16);
            assert_eq!(lossless_bit_depth(&params), None);
        }

        // ALAC falls back to its magic cookie when bits_per_sample is missing or zero
        let mut cookie = [0u8; 24];
        cookie[5] = 24;
        let mut alac = AudioCodecParameters::new();
        alac.for_codec(CODEC_ID_ALAC)
            .with_extra_data(Box::from(cookie));
        assert_eq!(lossless_bit_depth(&alac), Some(24));
        alac.with_bits_per_sample(0);
        assert_eq!(lossless_bit_depth(&alac), Some(24));
        alac.with_bits_per_sample(16);
        assert_eq!(lossless_bit_depth(&alac), Some(16));

        // linear PCM and FLAC reject zero bit depth
        let mut pcm = AudioCodecParameters::new();
        pcm.for_codec(CODEC_ID_PCM_S16LE).with_bits_per_sample(0);
        assert_eq!(lossless_bit_depth(&pcm), None);
        pcm.with_bits_per_sample(16);
        assert_eq!(lossless_bit_depth(&pcm), Some(16));

        let mut flac = AudioCodecParameters::new();
        flac.for_codec(CODEC_ID_FLAC).with_bits_per_sample(0);
        assert_eq!(lossless_bit_depth(&flac), None);
        flac.with_bits_per_sample(24);
        assert_eq!(lossless_bit_depth(&flac), Some(24));
    }
}
