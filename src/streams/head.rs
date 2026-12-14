//! Fetches the next stream's first bytes ahead, so its download need not wait
//! on googlevideo's slow first answer.

use std::io::Read;

use reqwest::{
    StatusCode,
    header::{CONTENT_RANGE, LOCATION, RANGE},
};
use url::Url;

use super::ResolvedStream;
use crate::http::{MAX_REDIRECTS, SyncResponse};

/// How much of the next stream `warm` fetches.
const HEAD_LEN: usize = 64 * 1024;

/// Pre-fetches the next stream's first bytes to hide googlevideo's cold-start delay.
/// Blocking, using `googlevideo_client` so the connection stays pooled for download.
pub fn warm(stream: &ResolvedStream) {
    if stream.sabr.is_some() || !crate::http::allowed(&stream.url) {
        return;
    }
    match first_bytes(&stream.url, &stream.headers) {
        Ok(bytes) if head_fits(bytes.len(), stream.size) => {
            let _ = stream.head.set(bytes);
        }
        Ok(_) => log::debug!("the next stream's first bytes do not fit its length"),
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

/// Sends `request(url)` and follows the redirects `follows` accepts by hand,
/// so each hop is checked; `range` is put back on every hop when given.
pub(crate) fn follow_googlevideo(
    url: &str,
    request: impl Fn(&str) -> reqwest::RequestBuilder,
    follows: impl Fn(StatusCode) -> bool,
    range: Option<&str>,
) -> Result<SyncResponse, HopError> {
    let mut current = url.to_owned();
    for _ in 0..=MAX_REDIRECTS {
        let response = crate::http::send_sync(request(&current))
            .map_err(|e| HopError::Send(e.without_url()))?;
        if !follows(response.status()) {
            return Ok(response);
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
    }
    Err(HopError::Refused("too many redirects".into()))
}

/// Sends a query-ranged `googlevideo.com` request, preserving `&range=` on every hop.
pub(crate) fn send_query_ranged(
    url: &str,
    headers: &[(String, String)],
    range: &str,
) -> Result<SyncResponse, Box<dyn std::error::Error>> {
    let request = |url: &str| {
        let mut request = crate::http::googlevideo_client().get(url);
        for (name, value) in headers {
            if !name.eq_ignore_ascii_case("range") {
                request = request.header(name, value);
            }
        }
        request
    };
    match follow_googlevideo(url, request, |s| s.is_redirection(), Some(range)) {
        Ok(response) => Ok(response
            .error_for_status()
            .map_err(reqwest::Error::without_url)?),
        Err(HopError::Send(e)) => Err(e.into()),
        Err(HopError::Refused(e)) => Err(e.into()),
    }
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
/// probes one stack byte to reject oversized responses.
fn read_head(mut reader: impl Read, content_length: Option<u64>) -> Result<Vec<u8>, String> {
    let cap = content_length
        .unwrap_or(HEAD_LEN as u64)
        .min(HEAD_LEN as u64) as usize;
    let mut bytes = vec![0u8; cap];
    let mut filled = 0;
    while filled < bytes.len() {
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
pub(super) fn first_bytes(url: &str, headers: &[(String, String)]) -> Result<Vec<u8>, String> {
    let last = HEAD_LEN as u64 - 1;
    let range = format!("0-{last}");
    let (response, query_ranged) = if let Some(ranged) = query_ranged_url(url, 0, last) {
        (
            send_query_ranged(&ranged, headers, &range).map_err(|e| e.to_string())?,
            true,
        )
    } else {
        let mut request = crate::http::blocking_client()
            .get(url)
            .header(RANGE, format!("bytes={range}"));
        for (name, value) in headers {
            if !name.eq_ignore_ascii_case("range") {
                request = request.header(name, value);
            }
        }
        let response = crate::http::send_sync(request)
            .and_then(SyncResponse::error_for_status)
            .map_err(|e| e.without_url().to_string())?;
        (response, false)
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
    read_head(response, content_length)
}

#[cfg(test)]
mod tests {
    use super::*;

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
            "https://rr1---sn-abc.googlevideo.com/videoplayback?sparams=a%2Cb&sig=x%2By%3D&range=0-65535"
        );
        assert_eq!(
            next_ranged_redirect(
                &ranged,
                "https://rr2.googlevideo.com/videoplayback?sparams=a%2Cb",
                &range
            )
            .unwrap(),
            "https://rr2.googlevideo.com/videoplayback?sparams=a%2Cb&range=0-65535"
        );
        assert!(
            next_ranged_redirect(&ranged, "https://www.youtube.com/watch", &range).is_err(),
            "off-domain redirect rejected"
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
            Some("bytes 0-65535/4171552"),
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
                Some("bytes 100-65535/4171552"),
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
            Some("bytes 0-65535/4171552"),
            Some(HEAD_LEN as u64)
        ));
    }

    #[test]
    fn read_head_keeps_exact_64k_capacity_and_rejects_overflow_or_empty() {
        let full = vec![0xABu8; HEAD_LEN];
        let got = read_head(std::io::Cursor::new(&full), Some(HEAD_LEN as u64)).unwrap();
        assert_eq!(got.len(), HEAD_LEN);
        assert_eq!(got.capacity(), HEAD_LEN, "no 64 KiB -> 128 KiB doubling");

        let no_hint = read_head(std::io::Cursor::new(&full), None).unwrap();
        assert_eq!(no_hint.len(), HEAD_LEN);
        assert_eq!(no_hint.capacity(), HEAD_LEN);

        let short = vec![1u8; 1000];
        let got_short = read_head(std::io::Cursor::new(&short), Some(1000)).unwrap();
        assert_eq!(got_short.len(), 1000);
        assert_eq!(got_short.capacity(), 1000);

        let over = vec![0xCDu8; HEAD_LEN + 1];
        assert!(read_head(std::io::Cursor::new(&over), None).is_err());
        assert!(read_head(std::io::Cursor::new(&[][..]), Some(0)).is_err());
    }
}
