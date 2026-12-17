//! Fetches the next stream's first bytes ahead, so its download need not wait
//! on googlevideo's slow first answer.

use std::{io::Read, sync::Arc};

use reqwest::{
    StatusCode,
    header::{ACCEPT_ENCODING, CONTENT_RANGE, LOCATION, RANGE},
};
use url::Url;

use super::{ResolvedStream, sabr::Cancel};
use crate::http::{MAX_REDIRECTS, SyncResponse};

/// How much of the next stream `warm` fetches: enough for container headers
/// and opening frames.
pub(crate) const HEAD_LEN: usize = 32 * 1024;

impl ResolvedStream {
    /// A stream of unknown length always starts at zero. Its first range would
    /// be discarded by `head_fits`, only to be fetched again on play.
    pub(crate) fn needs_head(&self) -> bool {
        self.size > 0 && self.file.is_none() && self.sabr.is_none() && self.head.get().is_none()
    }
}

/// Pre-fetches the next stream's first bytes to hide googlevideo's cold-start delay.
/// Blocking, using `googlevideo_client` so the connection stays pooled for download.
pub fn warm(stream: &ResolvedStream) {
    if !stream.needs_head()
        || !crate::http::allowed(&stream.url)
        || Arc::strong_count(&stream.head) <= 1
    {
        return;
    }
    let still_wanted = || Arc::strong_count(&stream.head) > 1;
    match first_bytes_with(&stream.url, &stream.headers, still_wanted) {
        Ok((bytes, redirected)) if head_fits(bytes.len(), stream.size) => {
            if let Some(target) = redirected {
                let _ = stream.redirected_url.set(target);
            }
            let _ = stream.head.set(bytes);
        }
        Ok(_) => log::debug!("the next stream's first bytes do not fit its length"),
        Err(e) if Arc::strong_count(&stream.head) <= 1 => {
            log::debug!("abandoned warm for an evicted stream: {e}");
        }
        Err(e) => log::debug!("could not warm the next stream: {e}"),
    }
}

/// Whether `len` bytes are the whole first range of a stream of `size`, as
/// the download carries on after them. One of unknown size is downloaded
/// without ranges, so from its start.
fn head_fits(len: usize, size: u64) -> bool {
    size > 0 && len as u64 == size.min(HEAD_LEN as u64)
}

/// Builds a `&range=offset-last` URL for `googlevideo.com` without re-encoding
/// signed query parameters.
pub(crate) fn query_ranged_url(url: &str, offset: u64, last: u64) -> Option<String> {
    if offset > last {
        return None;
    }
    let parsed = Url::parse(url).ok()?;
    if !crate::http::within(&parsed, &["googlevideo.com"]) {
        return None;
    }
    Some(crate::http::set_raw_query_param(
        url,
        "range",
        &format!("{offset}-{last}"),
    ))
}

/// A redirect hop, refused unless it stays on `googlevideo.com` over https.
pub(crate) fn googlevideo_hop(current: &str, location: &str) -> Result<Url, String> {
    let base = Url::parse(current).map_err(|e| e.to_string())?;
    let next = base.join(location).map_err(|e| e.to_string())?;
    if !crate::http::within(&next, &["googlevideo.com"]) {
        let origin = next.origin().ascii_serialization();
        return Err(format!("blocked a redirect to {origin}"));
    }
    Ok(next)
}

/// Resolves a redirect hop within `googlevideo.com`, re-applying `&range=`.
pub(crate) fn next_ranged_redirect(
    current: &str,
    location: &str,
    range: &str,
) -> Result<String, String> {
    let next = googlevideo_hop(current, location)?;
    Ok(crate::http::set_raw_query_param(
        next.as_str(),
        "range",
        range,
    ))
}

pub(crate) enum HopError {
    Send(reqwest::Error),
    Refused(String),
}

/// Removes `name=...` from a raw URL query string without re-encoding signed params.
pub(crate) fn strip_raw_query_param(url: &str, name: &str) -> String {
    let (without_frag, frag) = match url.split_once('#') {
        Some((before, after)) => (before, Some(after)),
        None => (url, None),
    };
    let Some((base, query)) = without_frag.split_once('?') else {
        return url.to_owned();
    };
    let mut out = String::with_capacity(url.len());
    out.push_str(base);
    let mut first = true;
    for part in query.split('&') {
        if part.is_empty() {
            continue;
        }
        let key = part.split_once('=').map_or(part, |(k, _)| k);
        if key == name {
            continue;
        }
        out.push(if first { '?' } else { '&' });
        out.push_str(part);
        first = false;
    }
    if let Some(frag) = frag {
        out.push('#');
        out.push_str(frag);
    }
    out
}

/// Follows googlevideo redirects manually, returning the final response and any learned hop URL.
fn follow_googlevideo_with_target(
    url: &str,
    request: impl Fn(&str) -> reqwest::RequestBuilder,
    follows: impl Fn(StatusCode) -> bool,
    range: Option<&str>,
    cancel: Option<&Arc<Cancel>>,
) -> Result<(SyncResponse, Option<String>), HopError> {
    let mut current = url.to_owned();
    let mut redirected = false;
    for _ in 0..=MAX_REDIRECTS {
        if cancel.is_some_and(|c| c.is_cancelled()) {
            return Err(HopError::Refused("download cancelled".into()));
        }
        let response = match cancel {
            Some(c) => crate::http::send_sync_cancel(request(&current), Arc::clone(c)),
            None => crate::http::send_sync(request(&current)),
        }
        .map_err(|e| HopError::Send(e.without_url()))?;
        if !follows(response.status()) {
            let learned = redirected.then(|| {
                if range.is_some() {
                    strip_raw_query_param(&current, "range")
                } else {
                    current
                }
            });
            return Ok((response, learned));
        }
        let location = response
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| HopError::Refused("redirect without Location".into()))?;
        current = match range {
            Some(range) => next_ranged_redirect(&current, location, range),
            None => googlevideo_hop(&current, location).map(String::from),
        }
        .map_err(HopError::Refused)?;
        redirected = true;
    }
    Err(HopError::Refused("too many redirects".into()))
}

/// Sends `request(url)` checking each accepted redirect hop and re-applying `range`.
/// Aborts both in-flight sends and streaming body reads promptly when `cancel` fires.
pub(crate) fn follow_googlevideo(
    url: &str,
    request: impl Fn(&str) -> reqwest::RequestBuilder,
    follows: impl Fn(StatusCode) -> bool,
    range: Option<&str>,
    cancel: Option<&Arc<Cancel>>,
) -> Result<SyncResponse, HopError> {
    follow_googlevideo_with_target(url, request, follows, range, cancel).map(|(r, _)| r)
}

/// Sends a query-ranged `googlevideo.com` request, returning any learned redirect base URL.
pub(crate) fn send_query_ranged_redirect(
    url: &str,
    headers: &[(String, String)],
    range: &str,
    cancel: Option<&Arc<Cancel>>,
) -> Result<(SyncResponse, Option<String>), Box<dyn std::error::Error>> {
    let request = |url: &str| {
        let mut request = crate::http::googlevideo_client()
            .get(url)
            .header(ACCEPT_ENCODING, "identity");
        for (name, value) in headers {
            if !name.eq_ignore_ascii_case("range") && !name.eq_ignore_ascii_case("accept-encoding")
            {
                request = request.header(name, value);
            }
        }
        request
    };
    match follow_googlevideo_with_target(url, request, |s| s.is_redirection(), Some(range), cancel)
    {
        Ok((response, target)) => Ok((
            response
                .error_for_status()
                .map_err(reqwest::Error::without_url)?,
            target,
        )),
        Err(HopError::Send(e)) => Err(e.into()),
        Err(HopError::Refused(e)) => Err(e.into()),
    }
}

/// Sends a query-ranged `googlevideo.com` request, preserving `&range=` on every hop.
pub(crate) fn send_query_ranged(
    url: &str,
    headers: &[(String, String)],
    range: &str,
    cancel: Option<&Arc<Cancel>>,
) -> Result<SyncResponse, Box<dyn std::error::Error>> {
    send_query_ranged_redirect(url, headers, range, cancel).map(|(r, _)| r)
}

fn head_response_ok(
    status: StatusCode,
    query_ranged: bool,
    content_range: Option<&str>,
    content_length: Option<u64>,
) -> bool {
    let from_start = content_range.is_some_and(|r| r.starts_with("bytes 0-"));
    if query_ranged {
        let status_ok = status == StatusCode::OK
            || (status == StatusCode::PARTIAL_CONTENT && (content_range.is_none() || from_start));
        return status_ok && content_length.is_none_or(|n| n <= HEAD_LEN as u64);
    }
    status == StatusCode::PARTIAL_CONTENT
        && from_start
        && content_length.is_some_and(|n| n <= HEAD_LEN as u64)
}

/// Reads up to `HEAD_LEN` bytes without doubling `Vec` capacity at EOF, then
/// probes one stack byte to reject oversized responses. Stops early if `still_wanted`
/// turns false so evicted prefetches don't drain the rest of the body.
fn read_head(
    mut reader: impl Read,
    content_length: Option<u64>,
    mut still_wanted: impl FnMut() -> bool,
) -> Result<Vec<u8>, String> {
    let cap = content_length
        .unwrap_or(HEAD_LEN as u64)
        .min(HEAD_LEN as u64) as usize;
    let mut bytes = vec![0u8; cap];
    let mut filled = 0;
    while filled < bytes.len() {
        if !still_wanted() {
            return Err("warm cancelled".into());
        }
        match reader.read(&mut bytes[filled..]) {
            Ok(0) => {
                bytes.truncate(filled);
                break;
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    if filled == bytes.len() && filled < HEAD_LEN {
        let mut extra = [0u8; 8 * 1024];
        while bytes.len() < HEAD_LEN {
            if !still_wanted() {
                return Err("warm cancelled".into());
            }
            let want = (HEAD_LEN - bytes.len()).min(extra.len());
            match reader.read(&mut extra[..want]) {
                Ok(0) => break,
                Ok(n) => bytes.extend_from_slice(&extra[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
    }
    if bytes.is_empty() {
        return Err("the answer is not the stream's first bytes".into());
    }
    if bytes.len() == HEAD_LEN {
        let mut probe = [0u8; 1];
        loop {
            if !still_wanted() {
                return Err("warm cancelled".into());
            }
            match reader.read(&mut probe) {
                Ok(0) => break,
                Ok(_) => return Err("the answer is not the stream's first bytes".into()),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.to_string()),
            }
        }
    }
    Ok(bytes)
}

/// A stream's first bytes, from an answer that starts at its first byte.
/// Blocking, so never call it on Tokio.
#[cfg(test)]
pub(super) fn first_bytes(url: &str, headers: &[(String, String)]) -> Result<Vec<u8>, String> {
    first_bytes_with(url, headers, || true).map(|(bytes, _)| bytes)
}

fn first_bytes_with(
    url: &str,
    headers: &[(String, String)],
    still_wanted: impl FnMut() -> bool,
) -> Result<(Vec<u8>, Option<String>), String> {
    let last = HEAD_LEN as u64 - 1;
    let range = format!("0-{last}");
    let (response, query_ranged, redirected) = if let Some(ranged) = query_ranged_url(url, 0, last)
    {
        let (resp, target) = send_query_ranged_redirect(&ranged, headers, &range, None)
            .map_err(|e| e.to_string())?;
        (resp, true, target)
    } else {
        let mut request = crate::http::blocking_client()
            .get(url)
            .header(RANGE, format!("bytes={range}"))
            .header(ACCEPT_ENCODING, "identity");
        for (name, value) in headers {
            if !name.eq_ignore_ascii_case("range") && !name.eq_ignore_ascii_case("accept-encoding")
            {
                request = request.header(name, value);
            }
        }
        let response = crate::http::send_sync(request)
            .and_then(SyncResponse::error_for_status)
            .map_err(|e| e.without_url().to_string())?;
        (response, false, None)
    };
    // Anything else may be the whole song, too much to read for a warm-up.
    let content_length = response.content_length();
    let ok = head_response_ok(
        response.status(),
        query_ranged,
        response
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok()),
        content_length,
    );
    if !ok {
        return Err("the answer is not the stream's first bytes".into());
    }
    let bytes = read_head(response, content_length, still_wanted)?;
    Ok((bytes, redirected))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_requests_a_head_we_cannot_use_or_already_have() {
        let mut stream = ResolvedStream::default();
        assert!(!stream.needs_head());
        stream.size = 1_048_576;
        assert!(stream.needs_head());
        stream.file = Some("track.webm".into());
        assert!(!stream.needs_head());
        stream.file = None;
        let copy = stream.clone();
        stream.head.set(vec![0; HEAD_LEN]).unwrap();
        assert!(!copy.needs_head());
    }

    #[test]
    fn keeps_only_a_whole_first_range() {
        assert!(head_fits(HEAD_LEN, 4171552));
        assert!(head_fits(1000, 1000), "a stream shorter than the range");
        assert!(!head_fits(HEAD_LEN - 1, 4171552), "cut short");
        assert!(!head_fits(1001, 1000), "longer than the stream");
        assert!(!head_fits(HEAD_LEN, 0), "unknown size");
    }

    #[test]
    fn builds_query_range_preserves_across_redirects_and_accepts_200_or_206() {
        let last = HEAD_LEN as u64 - 1;
        let range = format!("0-{last}");
        let url = "https://rr1---sn-abc.googlevideo.com/videoplayback?sparams=a%2Cb&sig=x%2By%3D";
        let ranged = query_ranged_url(url, 0, last).unwrap();
        assert_eq!(
            ranged,
            "https://rr1---sn-abc.googlevideo.com/videoplayback?sparams=a%2Cb&sig=x%2By%3D&range=0-32767"
        );
        assert_eq!(
            next_ranged_redirect(
                &ranged,
                "https://rr2.googlevideo.com/videoplayback?sparams=a%2Cb",
                &range
            )
            .unwrap(),
            "https://rr2.googlevideo.com/videoplayback?sparams=a%2Cb&range=0-32767"
        );
        assert!(
            next_ranged_redirect(&ranged, "https://www.youtube.com/watch", &range).is_err(),
            "off-domain redirect rejected"
        );
        assert!(
            googlevideo_hop(&ranged, "https://user:pass@rr2.googlevideo.com/v").is_err(),
            "userinfo rejected"
        );
        assert!(
            googlevideo_hop(&ranged, "https://rr2.googlevideo.com:8443/v").is_err(),
            "non-443 port rejected"
        );
        assert_eq!(
            strip_raw_query_param(
                "https://rr2.googlevideo.com/v?sparams=a%2Cb&range=0-32767&sig=1",
                "range"
            ),
            "https://rr2.googlevideo.com/v?sparams=a%2Cb&sig=1"
        );

        assert!(head_response_ok(
            StatusCode::OK,
            true,
            None,
            Some(HEAD_LEN as u64)
        ));
        assert!(head_response_ok(
            StatusCode::PARTIAL_CONTENT,
            true,
            Some("bytes 0-32767/4171552"),
            Some(HEAD_LEN as u64)
        ));
        assert!(head_response_ok(StatusCode::OK, true, None, None));
        assert!(
            !head_response_ok(StatusCode::OK, true, None, Some(HEAD_LEN as u64 + 1)),
            "oversized 200 rejected"
        );
        assert!(
            !head_response_ok(
                StatusCode::PARTIAL_CONTENT,
                true,
                Some("bytes 100-32767/4171552"),
                Some(HEAD_LEN as u64 - 100)
            ),
            "wrong starting offset"
        );
        assert!(
            !head_response_ok(StatusCode::OK, false, None, Some(HEAD_LEN as u64)),
            "header-ranged fetch still requires 206"
        );
        assert!(head_response_ok(
            StatusCode::PARTIAL_CONTENT,
            false,
            Some("bytes 0-32767/4171552"),
            Some(HEAD_LEN as u64)
        ));
    }

    #[test]
    fn read_head_keeps_exact_32k_capacity_and_stops_when_abandoned() {
        let full = vec![0xABu8; HEAD_LEN];
        let got = read_head(std::io::Cursor::new(&full), Some(HEAD_LEN as u64), || true).unwrap();
        assert_eq!(got.len(), HEAD_LEN);
        assert_eq!(got.capacity(), HEAD_LEN, "no 32 KiB -> 64 KiB doubling");

        let no_hint = read_head(std::io::Cursor::new(&full), None, || true).unwrap();
        assert_eq!(no_hint.len(), HEAD_LEN);
        assert_eq!(no_hint.capacity(), HEAD_LEN);

        let short = vec![1u8; 1000];
        let got_short = read_head(std::io::Cursor::new(&short), Some(1000), || true).unwrap();
        assert_eq!(got_short.len(), 1000);
        assert_eq!(got_short.capacity(), 1000);

        let over = vec![0xCDu8; HEAD_LEN + 1];
        assert!(read_head(std::io::Cursor::new(&over), None, || true).is_err());
        assert!(read_head(std::io::Cursor::new(&[][..]), Some(0), || true).is_err());
        assert!(
            read_head(std::io::Cursor::new(&full), Some(HEAD_LEN as u64), || {
                false
            })
            .is_err(),
            "abandoned warm stops before reading"
        );

        // Pre-cancelled range request exits immediately without touching the network.
        let cancelled = Arc::new(Cancel::default());
        cancelled.cancel();
        assert!(
            send_query_ranged(
                "https://rr1.googlevideo.com/videoplayback?range=0-32767",
                &[],
                "0-32767",
                Some(&cancelled)
            )
            .is_err()
        );
    }
}
